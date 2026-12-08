use super::declarations::{claim_fixture, connect_work, register};
use super::*;
use anyhow::Result;
use reqwest::StatusCode;
use reqwest::blocking::Response;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

fn json_response(response: Response) -> Value {
    let status = response.status();
    let body = response.text().unwrap();
    assert!(status.is_success(), "{status}: {body}");
    serde_json::from_str(&body).unwrap()
}

pub(super) fn success(cmd: &mut Command) -> Value {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

pub(super) fn serve(path: &Path) -> (Process, String) {
    serve_at(path, "127.0.0.1:0")
}

pub(super) fn serve_command(path: &Path, listen: &str) -> Command {
    let mut cli = command();
    cli.env("SHUNT_SERVER_SEED", SEED)
        .args(["serve", "--listen", listen, "--deployment"])
        .arg(path);
    cli
}

fn serve_at(path: &Path, listen: &str) -> (Process, String) {
    spawn_server(&mut serve_command(path, listen))
}

fn spawn_server(command: &mut Command) -> (Process, String) {
    let mut child = Process(command.stdout(Stdio::piped()).spawn().unwrap());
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
                "--project",
                &format!("{instance}/default"),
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
    let initialized = success(
        maintenance("init")
            .args(["--deployment"])
            .arg(&source)
            .args([
                "--user",
                "alice",
                "--fingerprint",
                proof["fingerprint"].as_str().unwrap(),
                "--initial-instance",
                "alpha",
            ]),
    );
    assert_eq!(initialized["instance"], "alpha");
    success(
        maintenance("create")
            .args(["--deployment"])
            .arg(&source)
            .args(["beta", "--owner", "alice"]),
    );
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
            .json(&json!({"base_revision":1,"source":"package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}"}))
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
    // Wait for the next availability tick so the two wall-clock ages are distinct.
    assert_eq!(frame(&mut stream)["instance_id"], "beta");
    // Observe a genuine offer in each instance without relying on offer rotation.
    // Pause only beta pickup long enough for alpha to become the next candidate.
    let beta_pickup = |revision, paused| {
        http()
            .put(format!(
                "{}/v1/projects/default/pickup",
                scoped(&url, "beta")
            ))
            .bearer_auth(owner)
            .json(&json!({"base_revision":revision,"paused":paused}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    beta_pickup(1, true);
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
    beta_pickup(2, false);
    // The older issue is in beta, not the lexicographically first instance.
    // Discard frames that may already have been in flight when pickup resumed.
    let oldest = (0..3)
        .map(|_| frame(&mut stream))
        .any(|offer| offer["instance_id"] == "beta");
    assert!(
        oldest,
        "the oldest eligible instance did not regain priority"
    );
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
    let reason = refused.text().unwrap();
    assert!(
        reason.contains("runner slot is occupied")
            || reason.contains("another project now has the next pickup offer"),
        "{reason}"
    );
    // With the first assignment committed the common slot itself must block the sibling.
    let occupied = register(&url, Uuid::new_v4(), losing_offer);
    assert_eq!(occupied.status(), StatusCode::CONFLICT);
    assert!(occupied.text().unwrap().contains("runner slot is occupied"));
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
        let cli = || {
            let mut cli = command();
            cli.env("SHUNT_SERVER", &url).env("SHUNT_API_KEY", owner);
            cli
        };
        let shown = success(cli().args(["issue", "show", &format!("{instance}/default/1")]));
        assert_eq!(shown["issue_id"], issue_in(instance));
        let shown_comments = success(
            cli()
                .env("SHUNT_PROJECT", format!("{instance}/default"))
                .args(["issue", "comments", issue_in(instance)]),
        );
        assert_eq!(shown_comments["items"][0]["body"], instance);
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

    // With the old charge cleared, probe only the held instance. Otherwise the
    // sibling's valid offer can win the global comparison before the hold check.
    let mut held_only = declaration.clone();
    held_only["enabled_agents"]
        .as_array_mut()
        .unwrap()
        .retain(|scope| scope["instance_id"] == winner_id);
    let held_stream = connect_work(&url, RUNNER, &held_only, WAIT)
        .error_for_status()
        .unwrap();
    let mut held_offer = winning_offer.clone();
    held_offer["generation"] = json!(super::declarations::generation(&held_stream));
    let held_launch = register(&url, Uuid::new_v4(), &held_offer);
    assert_eq!(held_launch.status(), StatusCode::CONFLICT);
    assert_eq!(held_launch.text().unwrap(), "dispatch held after restore");
    drop(held_stream);

    // The matching stop released the charge, so the activated sibling can run
    // even while the original instance remains held.
    let mut stream = open(&url);
    let offer = frame(&mut stream);
    assert_eq!(offer["instance_id"], sibling_id);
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
        let reference = instance.map_or_else(|| "1".to_owned(), |id| format!("{id}/default/1"));
        command()
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", owner)
            .args(["issue", "show", &reference])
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
    let list_workflows =
        |instance, key| get(&format!("{url}/instances/{instance}/v1/workflows"), key);
    let work = json_response(list_workflows("work", &alice));
    assert!(
        work["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|head| head["id"] == workflow.to_string())
    );
    let lab = json_response(list_workflows("lab", &bob));
    assert_eq!(lab["items"].as_array().unwrap().len(), 1);
    assert_ne!(lab["items"][0]["id"], workflow.to_string());
    assert_eq!(
        list_workflows("lab", &alice).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(list_workflows("work", &bob).status(), StatusCode::FORBIDDEN);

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
fn serve_rejects_standalone_flags() {
    let fixture = tempfile::tempdir().unwrap();
    let db = fixture.path().join("standalone.sqlite");
    let output = command()
        .args(["serve", "--database"])
        .arg(&db)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("unexpected argument '--database'"),
        "{error}"
    );
    assert!(!db.exists());
}

/// One-instance operator setup uses exactly the same registry, API routing,
/// and offline maintenance path as a deployment with several instances.
#[test]
fn single_named_instance_bootstraps_and_restores_through_deployment_cli() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let bundle = root.path().join("backup");
    let restored = root.path().join("restored");
    let owner = initialize_one(&source, "work");
    let owner = owner.trim();

    let online = |url: &str| {
        let mut cli = command();
        cli.env("SHUNT_SERVER", url)
            .env("SHUNT_API_KEY", owner)
            .env_remove("SHUNT_PROJECT");
        cli
    };
    let (server, url) = serve(&source);
    assert_eq!(
        success(online(&url).args(["instance", "list"])),
        json!(["work"])
    );
    let created = success(online(&url).args([
        "--project",
        "work/default",
        "issue",
        "create",
        "--title",
        "Deployment fixture",
    ]));
    let id = created["issue_id"].as_str().unwrap();
    assert_eq!(
        success(online(&url).args(["issue", "show", "work/default/1"]))["issue_id"],
        id
    );
    assert!(
        !get(&format!("{url}/v1/projects/default/issues/1"), owner)
            .status()
            .is_success(),
        "a deployment with one instance must not infer an instance for a human key"
    );
    shutdown(server);

    success(
        maintenance("backup")
            .arg("--deployment")
            .arg(&source)
            .arg(&bundle),
    );
    success(maintenance("verify").arg(&bundle));
    success(maintenance("restore").arg(&bundle).arg(&restored));
    let (server, url) = serve(&restored);
    assert_eq!(
        success(
            online(&url)
                .env("SHUNT_PROJECT", "work/default")
                .args(["issue", "show", id]),
        )["title"],
        "Deployment fixture"
    );
    let hold = success(online(&url).args(["--instance", "work", "restore", "status"]));
    assert!(hold["restore_id"].is_string());
    shutdown(server);
}

#[test]
fn named_issue_collection_requires_a_project_except_for_admitted_run_listing() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let created = instance.issue(&["create", "--title", "Explicit project"]);
    let id = &created["issue_id"];
    let unqualified = format!("{}/v1/issues", instance.url);
    let response = get(&unqualified, &instance.owner);
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.text().unwrap(), "an explicit project is required");
    assert_eq!(
        post(
            &unqualified,
            &instance.owner,
            json!({"title":"No implicit project","request_id":Uuid::new_v4()}),
        )
        .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let qualified = format!("{}/v1/projects/default/issues", instance.url);
    let list = json_response(get(&qualified, &instance.owner));
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(&list["items"][0]["issue_id"], id);

    let (stream, launch) = instance.launch_default_agent();
    let run = launch["run_id"].as_str().unwrap();
    let key = launch["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    let root_collection = format!("{}/v1/issues", instance.origin);
    let run_list = || {
        get(
            &format!("{root_collection}?run_id={run}&execution_id={execution}"),
            key,
        )
    };
    assert_eq!(run_list().status(), StatusCode::FORBIDDEN);
    post(
        &format!("{}/v1/runs/{run}/start", instance.origin),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let list = json_response(run_list());
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(&list["items"][0]["issue_id"], id);
    drop(stream);
    shutdown(server);
}

/// A named instance for tests that need both registry and instance endpoints.
pub(super) struct NamedInstance {
    pub(super) origin: String,
    pub(super) url: String,
    pub(super) owner: String,
    id: String,
    deployment: PathBuf,
}

impl NamedInstance {
    pub(super) fn start(root: &Path, id: &str) -> (Process, Self) {
        Self::start_with(root, id, |_| {})
    }

    pub(super) fn start_with(
        root: &Path,
        id: &str,
        configure: impl FnOnce(&mut Command),
    ) -> (Process, Self) {
        let deployment = root.join("deployment");
        let owner = initialize_one(&deployment, id).trim().to_owned();
        Self::open_with(deployment, id, owner, configure)
    }

    pub(super) fn open(deployment: PathBuf, id: &str, owner: String) -> (Process, Self) {
        Self::open_with(deployment, id, owner, |_| {})
    }

    fn open_with(
        deployment: PathBuf,
        id: &str,
        owner: String,
        configure: impl FnOnce(&mut Command),
    ) -> (Process, Self) {
        let mut cli = serve_command(&deployment, "127.0.0.1:0");
        configure(&mut cli);
        let (server, origin) = spawn_server(&mut cli);
        let url = format!("{origin}/instances/{id}");
        (
            server,
            Self {
                origin,
                url,
                owner,
                id: id.to_owned(),
                deployment,
            },
        )
    }

    pub(super) fn backup(&self, bundle: &Path) -> Command {
        let mut cli = maintenance("backup");
        cli.arg("--deployment").arg(&self.deployment).arg(bundle);
        cli
    }

    pub(super) fn cli(&self) -> Command {
        let mut cli = command();
        cli.env("SHUNT_SERVER", &self.origin)
            .env("SHUNT_API_KEY", &self.owner);
        cli
    }

    pub(super) fn instance_cli(&self) -> Command {
        let mut cli = self.cli();
        cli.arg("--instance").arg(&self.id);
        cli
    }

    pub(super) fn restart(self, server: Process) -> (Process, Self) {
        shutdown(server);
        self.reopen()
    }

    pub(super) fn reopen(self) -> (Process, Self) {
        Self::open(self.deployment, &self.id, self.owner)
    }

    pub(super) fn reopen_on_same_origin(self) -> (Process, Self) {
        let (server, origin) = serve_at(
            &self.deployment,
            self.origin.strip_prefix("http://").unwrap(),
        );
        assert_eq!(origin, self.origin);
        (server, self)
    }

    pub(super) fn install_default_workflow(&self, mut definition: Value) -> Value {
        definition.as_object_mut().unwrap().remove("revision");
        let workflow = json_response(post(
            &format!("{}/v1/workflows", self.url),
            &self.owner,
            definition,
        ));
        let project = format!("{}/v1/projects/default", self.url);
        let pickup = json_response(get(&format!("{project}/pickup"), &self.owner));
        http()
            .put(format!("{project}/default-workflow"))
            .bearer_auth(&self.owner)
            .json(&json!({"base_revision":pickup["default_workflow_revision"],
                         "workflow_id":workflow["id"]}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        workflow
    }

    pub(super) fn set_policy(&self, base_revision: u32, source: &str) {
        http()
            .put(format!("{}/v1/policy", self.url))
            .bearer_auth(&self.owner)
            .json(&json!({"base_revision":base_revision,"source":source}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }

    pub(super) fn configure_fixed_runner(&self) {
        super::register_fixture_runner_as(&self.origin, &self.owner, RUNNER).unwrap();
        self.set_policy(
            1,
            "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
        );
    }

    pub(super) fn write_prompt(&self, id: Uuid, base_revision: u32, body: &str) {
        let response = http()
            .put(format!("{}/v1/projects/default/context/items/{id}", self.url))
            .bearer_auth(&self.owner)
            .json(&json!({"base_revision":base_revision,"item":{
                "name":"fixture-prompt","position":0,"scope":{"scope":"project","project_id":"default"},
                "payload":{"kind":"prompt","body":body}
            }}))
            .send()
            .unwrap();
        json_response(response);
    }

    pub(super) fn declare_repo(&self, repo: &Path, reference: &str, checkout_dir: &str) {
        super::declare_fixture_repository_as(&self.url, &self.owner, repo, reference, checkout_dir);
    }

    pub(super) fn issue(&self, args: &[&str]) -> Value {
        success(
            self.cli()
                .env("SHUNT_PROJECT", format!("{}/default", self.id))
                .arg("issue")
                .args(args),
        )
    }

    pub(super) fn default_scope(&self) -> shunt::runner_declaration::EnabledAgent {
        use shunt::runner_declaration::EnabledAgent;
        let project = json_response(get(
            &format!("{}/v1/projects/default/pickup", self.url),
            &self.owner,
        ));
        EnabledAgent {
            instance_id: Some(self.id.clone()),
            project_id: "default".into(),
            workflow: project["default_workflow_id"].as_str().unwrap().into(),
            state: WorkflowStateId::IMPLEMENT.as_str().into(),
        }
    }

    pub(super) fn runner(&self, origin: &str) -> Command {
        let mut cli = runner_command(origin);
        cli.arg("--enable-agent")
            .arg(format!("{}/default", self.id));
        cli
    }

    pub(super) fn run_command(&self, origin: &str, shell: &str, args: &[&Path]) -> Process {
        Process(
            self.runner(origin)
                .args(["--", "/bin/sh", "-ec", shell, "fixture"])
                .args(args)
                .spawn()
                .unwrap(),
        )
    }

    pub(super) fn default_declaration(&self) -> Value {
        use shunt::runner_declaration::Declaration;
        serde_json::to_value(
            Declaration::local_command().with_enabled_agents(Some(vec![self.default_scope()])),
        )
        .unwrap()
    }

    pub(super) fn default_availability(&self) -> Response {
        self.open_availability(RUNNER, WAIT)
    }

    pub(super) fn availability(&self, runner_key: &str, deadline: Duration) -> BufReader<Response> {
        BufReader::new(self.open_availability(runner_key, deadline))
    }

    fn open_availability(&self, runner_key: &str, deadline: Duration) -> Response {
        connect_work(
            &self.origin,
            runner_key,
            &self.default_declaration(),
            deadline,
        )
        .error_for_status()
        .unwrap()
    }

    pub(super) fn restore_copy(&self, bundle: &Path, destination: &Path) {
        success(&mut self.backup(bundle));
        success(maintenance("restore").arg(bundle).arg(destination));
    }

    pub(super) fn launch_default_agent(&self) -> (BufReader<Response>, Value) {
        let mut stream = BufReader::new(self.default_availability());
        let offer = frame(&mut stream);
        let launch = json_response(register(&self.origin, Uuid::new_v4(), &offer));
        (stream, launch)
    }

    pub(super) fn history(&self, run: &str) -> Value {
        json_response(get(&format!("{}/v1/agents/{run}", self.url), &self.owner))
    }

    pub(super) fn database(&self) -> PathBuf {
        let path = self.deployment.join("registry.sqlite3");
        let file_id = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row(
                "SELECT file_id FROM deployment_instances WHERE id=?1",
                [&self.id],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        self.deployment
            .join("instances")
            .join(format!("{file_id}.sqlite3"))
    }
}

pub(super) fn maintenance(subcommand: &str) -> Command {
    let mut cli = command();
    cli.env("SHUNT_SERVER_SEED", SEED)
        .args(["instance", subcommand]);
    cli
}

pub(super) fn initialize_one(deployment: &Path, instance: &str) -> String {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(deployment)
        .unwrap();
    let key_dir = tempfile::tempdir().unwrap();
    let key_path = key_dir.path().join("owner.key");
    let proof = success(
        command()
            .args(["member", "key", "--key-file"])
            .arg(&key_path),
    );
    let initialized = success(
        maintenance("init")
            .arg("--deployment")
            .arg(deployment)
            .args([
                "--user",
                "alice",
                "--initial-instance",
                instance,
                "--fingerprint",
            ])
            .arg(proof["fingerprint"].as_str().unwrap()),
    );
    assert_eq!(initialized["instance"], instance);
    fs::read_to_string(key_path).unwrap()
}

#[test]
fn incompatible_instance_database_is_left_untouched() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let database = instance.database();
    shutdown(server);
    fs::remove_file(&database)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&database)?;
    let bundle = root.path().join("bundle");
    {
        let db = Connection::open(&database)?;
        db.execute_batch(
            "CREATE TABLE fixture(task TEXT);
             INSERT INTO fixture VALUES ('preserve these bytes');",
        )?;
    }
    let before = std::fs::read(&database)?;
    let server = serve_command(&instance.deployment, "127.0.0.1:0").output()?;
    assert!(!server.status.success());
    assert!(
        server.stdout.is_empty(),
        "incompatible instance announced readiness"
    );
    assert!(!instance.backup(&bundle).output()?.status.success());
    assert!(!bundle.exists());
    assert_eq!(std::fs::read(&database)?, before);
    Ok(())
}

#[test]
fn restart_recovers_an_interrupted_sqlite_transaction() -> Result<()> {
    use anyhow::ensure;
    const WRITER_DATABASE: &str = "SHUNT_TEST_HOT_JOURNAL_DATABASE";
    if let Some(database) = std::env::var_os(WRITER_DATABASE) {
        let database = Path::new(&database);
        let db = Connection::open(database)?;
        // A small cache spills changed pages and syncs the rollback journal
        // before the transaction commits.
        db.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             PRAGMA cache_size=8;
             PRAGMA cache_spill=ON;
             BEGIN EXCLUSIVE;
             UPDATE issues SET task=replace(task,'committed','tentative');",
        )?;
        std::fs::write(database.with_extension("spilled"), [])?;
        std::io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }

    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let database = instance.database();
    let title = format!("committed {}", "a".repeat(3000));
    for _ in 0..32 {
        instance.issue(&["create", "--title", &title]);
    }
    shutdown(server);
    let committed = std::fs::read(&database)?;
    let mut writer = Process(
        Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "deployment::restart_recovers_an_interrupted_sqlite_transaction",
            ])
            .env_clear()
            .env(WRITER_DATABASE, &database)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !database.with_extension("spilled").exists() {
        ensure!(writer.0.try_wait()?.is_none(), "fixture writer exited");
        ensure!(Instant::now() < deadline, "fixture writer did not spill");
        thread::sleep(Duration::from_millis(10));
    }
    writer.0.kill()?;
    assert!(!writer.0.wait()?.success());
    let journal = database.with_extension("sqlite3-journal");
    let bytes = std::fs::read(&journal)?;
    assert!(bytes.len() > 512 && bytes[..8] != [0; 8]);
    assert!(std::fs::read(&database)? != committed);

    let rejected = root.path().join("hot-backup");
    let output = instance.backup(&rejected).output()?;
    assert!(!output.status.success() && !rejected.exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("database sidecar present"));

    let (server, instance) = instance.reopen();
    assert_eq!(instance.issue(&["show", "1"])["title"], title);
    shutdown(server);
    assert!(!journal.exists());
    let db = Connection::open(&database)?;
    let rows: (i64, i64) = db.query_row(
        "SELECT count(*),sum(task=?1) FROM issues",
        [&title],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(rows, (32, 32));
    Ok(())
}

#[test]
fn qualified_owner_transition_runs_a_non_backlog_action() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let active = Uuid::new_v4();
    let done = Uuid::new_v4();
    instance.install_default_workflow(json!({
        "id":Uuid::new_v4(),"name":"Operator workflow","initial_state_id":active,
        "states":[
            {"id":active,"name":"Work","position":0,"category":"active"},
            {"id":done,"name":"Done","position":1,"category":"terminal"},
        ],
        "transitions":[
            {"id":Uuid::new_v4(),"action":"close","source_state_id":active,
             "destination_state_id":done,"actors":[{"kind":"user"}],"requirements":[]},
            {"id":Uuid::new_v4(),"action":"reopen","source_state_id":done,
             "destination_state_id":active,"actors":[{"kind":"user"}],"requirements":[]},
        ],
    }));
    instance.set_policy(
        1,
        "package shunt.routing\ndestination := {\"kind\":\"any_user\"}",
    );
    instance.issue(&["create", "--title", "Owner closes and reopens"]);
    let reference = "work/default/1";
    for (action, from, to) in [("close", active, done), ("reopen", done, active)] {
        wait_until(|| {
            instance.issue(&["actions", reference])["available_actions"] == json!([action])
        });
        let before = instance.issue(&["actions", reference]);
        assert_eq!(before["workflow_state"], from.to_string());
        let changed = instance.issue(&[
            "transition",
            reference,
            action,
            "--base-version",
            &before["version"].to_string(),
            "--workflow-revision",
            &before["workflow_revision"].to_string(),
        ]);
        assert_eq!(changed["workflow_state"], to.to_string());
        assert_eq!(
            instance.issue(&["show", reference])["workflow_state"],
            to.to_string()
        );
    }
}

#[test]
fn deployment_backup_and_restore_preserve_a_private_copy_and_report_live_work() -> Result<()> {
    for has_claim in [false, true] {
        let root = tempfile::tempdir()?;
        let (server, instance) = NamedInstance::start(root.path(), "work");
        let database = instance.database();
        if has_claim {
            instance.configure_fixed_runner();
        }
        let task = "preserve issue through offline backup";
        let issue = instance.issue(&["create", "--title", task]);
        let issue_id = issue["issue_id"].as_str().unwrap();
        let run = if has_claim {
            let agent =
                super::blockers::Agent::admit(&instance.origin, instance.launch_default_agent());
            agent.claim(&instance.origin, issue_id);
            Some(agent)
        } else {
            None
        };
        shutdown(server);

        let bundle = root.path().join("bundle");
        let destination = root.path().join("restored");
        let before = fs::read(&database)?;
        let schema: u32 =
            Connection::open(&database)?.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let snapshot_report = success(&mut instance.backup(&bundle));
        let details = &snapshot_report["instances"]["work"];
        let live = u8::from(has_claim);
        assert_eq!(
            details,
            &json!({"schema":schema,"live_claims":live,"stop_holds":live})
        );
        assert_eq!(success(maintenance("verify").arg(&bundle)), snapshot_report);

        let restored_report = success(maintenance("restore").arg(&bundle).arg(&destination));
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(destination.join("restore-manifest.json"))?)?,
            restored_report
        );
        let restored_detail = &restored_report["instances"]["work"];
        for field in ["schema", "live_claims", "stop_holds"] {
            assert_eq!(restored_detail[field], details[field]);
        }
        assert_eq!(restored_report["deployment"], snapshot_report["deployment"]);
        assert!(restored_detail["restore"]["restore_id"].is_string());
        for (verb, details) in [("verify", details), ("restore", restored_detail)] {
            let output = maintenance(verb).arg("--help").output()?;
            assert!(output.status.success());
            let help = String::from_utf8(output.stdout)?;
            assert!(help.contains("\n  live_claims: number,\n  stop_holds: number,\n"));
            assert!(help.contains("\n  restore?: RestoreInfo,\n"));
            assert_eq!(details.get("restore").is_some(), verb == "restore");
        }

        let name = database.file_name().unwrap();
        let snapshot_db = bundle.join("instances").join(name);
        let restored_db = destination.join("instances").join(name);
        for directory in [&bundle, &destination] {
            assert_eq!(fs::metadata(directory)?.permissions().mode() & 0o777, 0o700);
        }
        for path in [&snapshot_db, &restored_db] {
            assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(before, fs::read(&database)?);
        assert_eq!(before, fs::read(&snapshot_db)?);
        assert_ne!(before, fs::read(&restored_db)?);
        assert!(
            !maintenance("restore")
                .arg(&bundle)
                .arg(&destination)
                .output()?
                .status
                .success()
        );
        let db =
            Connection::open_with_flags(restored_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let events: u64 = db.query_row(
            "SELECT count(*) FROM activity WHERE issue_id=? AND kind='issue_created'",
            [issue_id],
            |r| r.get(0),
        )?;
        assert_eq!(events, 1);
        drop(db);
        let (server, restored) = NamedInstance::open(destination, "work", instance.owner);
        assert_eq!(restored.issue(&["show", issue_id])["title"], task);
        if let Some(run) = run {
            let history = restored.history(run.id());
            assert_eq!(history["claims"][0]["issue_id"], issue_id);
            assert_eq!(history["stop_pending"], true);
        }
        shutdown(server);
    }
    Ok(())
}

#[test]
fn qualified_run_references_require_the_authenticated_instance() {
    let root = tempfile::tempdir().unwrap();
    let deployment = root.path().join("deployment");
    let owner = initialize_one(&deployment, "work").trim().to_owned();
    success(
        maintenance("create")
            .arg("--deployment")
            .arg(&deployment)
            .args(["other", "--owner", "alice"]),
    );
    let (server, instance) = NamedInstance::open(deployment, "work", owner);
    instance.configure_fixed_runner();
    let local = instance.issue(&["create", "--title", "Local issue"]);
    let foreign = new_issue(&instance.origin, &instance.owner, "other");
    let local_detail = instance.issue(&["show", "1"]);
    assert_eq!(local_detail["issue_id"], local["issue_id"]);
    let foreign_detail = success(instance.cli().args(["issue", "show", "other/default/1"]));
    assert_eq!(foreign_detail["issue_id"], foreign["issue_id"]);
    assert_eq!(foreign_detail["number"], local_detail["number"]);
    assert_ne!(foreign["issue_id"], local["issue_id"]);
    let id = local["issue_id"].as_str().unwrap();
    let agent = super::blockers::Agent::admit(&instance.origin, instance.launch_default_agent());

    let cli = |args: &[&str]| {
        let mut cmd = command();
        cmd.env("SHUNT_SERVER", &instance.origin)
            .env("SHUNT_API_KEY", agent.key())
            .env("SHUNT_AGENT_RUN", agent.id())
            .env("SHUNT_AGENT_EXECUTION", agent.execution.to_string())
            .args(args);
        cmd
    };
    let expected = success(&mut cli(&["issue", "show", "1"]));
    for reference in ["default/1", "work/default/1", id] {
        assert_eq!(success(&mut cli(&["issue", "show", reference])), expected);
    }
    assert_eq!(expected["issue_id"], id);
    for (project, reference) in [
        ("work/default", id),
        ("work/default", "1"),
        ("work/default", "default/1"),
        ("default", "work/default/1"),
        ("auto", "1"),
    ] {
        assert_eq!(
            success(&mut cli(&[
                "--project",
                project,
                "issue",
                "show",
                reference
            ])),
            expected
        );
    }
    assert_eq!(
        success(cli(&["issue", "show", "1"]).env("SHUNT_PROJECT", "other/default")),
        expected,
        "the run key, not the ambient project, chooses the default"
    );
    for reference in ["1", id] {
        let wrong = cli(&["--project", "other/default", "issue", "show", reference])
            .output()
            .unwrap();
        assert!(
            !wrong.status.success() && wrong.stdout.is_empty(),
            "{wrong:?}"
        );
        assert!(String::from_utf8_lossy(&wrong.stderr).contains("HTTP 404"));
    }
    let wrong = cli(&["issue", "show", "other/default/1"]).output().unwrap();
    assert!(
        !wrong.status.success() && wrong.stdout.is_empty(),
        "{wrong:?}"
    );
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("HTTP 404"));
    let author = |reference: &str| {
        cli(&[
            "issue",
            "comment",
            reference,
            "--body",
            "Scoped comment",
            "--blind",
        ])
        .output()
        .unwrap()
    };
    let authored = author("work/default/1");
    assert!(authored.status.success(), "{authored:?}");
    let wrong = author("other/default/1");
    assert!(
        !wrong.status.success() && wrong.stdout.is_empty(),
        "{wrong:?}"
    );
    assert_eq!(
        instance.issue(&["comments", id])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let create = |blocked_by, blocks| {
        cli(&[
            "issue",
            "create",
            "--title",
            "New dependency",
            "--blocked-by",
            blocked_by,
            "--blocks",
            blocks,
        ])
        .output()
        .unwrap()
    };
    let foreign = create("other/default/1", id);
    assert!(
        !foreign.status.success() && foreign.stdout.is_empty(),
        "{foreign:?}"
    );
    assert!(String::from_utf8_lossy(&foreign.stderr).contains("HTTP 404"));
    let mixed = create("work/default/1", "other/default/1");
    assert!(
        !mixed.status.success() && mixed.stdout.is_empty(),
        "{mixed:?}"
    );
    assert!(String::from_utf8_lossy(&mixed.stderr).contains("cannot cross instances"));
    let created = success(&mut cli(&[
        "issue",
        "create",
        "--title",
        "New dependency",
        "--blocked-by",
        "work/default/1",
    ]));
    let view = instance.issue(&["show", created["issue_id"].as_str().unwrap()]);
    assert_eq!(view["status"], "quarantined");
    assert_eq!(view["blockers"][0]["issue_id"], id);

    shutdown(server);
}

#[test]
fn offline_backup_omits_an_empty_rollback_journal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (server, instance) = NamedInstance::start(root.path(), "work");
    instance.issue(&["create", "--title", "Preserved without a rollback journal"]);
    let database = instance.database();
    shutdown(server);
    let journal = database.with_extension("sqlite3-journal");
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&journal)?;
    let bundle = root.path().join("bundle");
    let report = success(&mut instance.backup(&bundle));
    assert_eq!(success(maintenance("verify").arg(&bundle)), report);
    assert_eq!(fs::metadata(&journal)?.len(), 0);
    assert!(
        !bundle
            .join("instances")
            .join(journal.file_name().unwrap())
            .exists()
    );
    Ok(())
}
