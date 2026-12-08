use super::declarations::{connect_work, generation, replace};
use super::deployment::NamedInstance;
use super::quarantine::post;
use super::restore::stop_server;
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

fn register(url: &str, credential: &str, name: &str, path: &Path) -> std::process::Output {
    command()
        .env("SHUNT_API_KEY", credential)
        .env("SHUNT_SERVER", url)
        .args(["runner", "register", name, "--key-file"])
        .arg(path)
        .output()
        .unwrap()
}

fn registration(output: std::process::Output) -> Value {
    assert!(output.status.success(), "runner registration failed");
    assert!(output.stderr.is_empty(), "registration wrote to stderr");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn registered_runner_survives_lost_ack_and_held_restore_with_exact_stop() {
    let root = tempfile::tempdir().unwrap();
    // The obsolete startup setting cannot provision an unregistered runner.
    let (server, instance) = NamedInstance::start_with(root.path(), "work", |server| {
        server.env("SHUNT_RUNNER_KEY", RUNNER);
    });
    let url = instance.origin.as_str();
    let declaration = instance.default_declaration();
    assert_eq!(connect_work(url, RUNNER, &declaration, WAIT).status(), 403);

    let path = root.path().join("runner.key");
    let name = "Build runner";
    let deny = register(url, RUNNER, name, &path);
    assert!(!deny.status.success() && deny.stdout.is_empty() && !path.exists());
    let proxy = super::proxy::Proxy::start(url.to_owned());
    let receipt = registration(register(&proxy.url, &instance.owner, name, &path));
    assert_eq!(
        proxy.traffic.lock().unwrap().runner_registrations,
        [receipt.clone(), receipt.clone()]
    );
    let runner = receipt["id"].as_str().unwrap();
    assert_eq!(receipt, json!({"id":runner,"name":name}));
    assert_eq!(Uuid::parse_str(runner).unwrap().get_version_num(), 4);
    drop(proxy);

    let info = fs::metadata(&path).unwrap();
    assert_eq!(info.mode() & 0o7777, 0o600);
    assert_eq!(info.nlink(), 1);
    let file = fs::read_to_string(&path).unwrap();
    let key = file.trim_end_matches('\n');
    assert!(key.starts_with("sk-shn-") && key.len() == 71);
    assert_eq!(
        registration(register(url, &instance.owner, name, &path)),
        receipt
    );
    assert!(fs::read_to_string(&path).unwrap() == file);

    let reject_registration = |name: &str, path: &Path, diagnostic: &str| {
        let result = register(url, &instance.owner, name, path);
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains(diagnostic));
    };
    reject_registration("Different runner", &path, "HTTP 409");
    let different = root.path().join("different.key");
    reject_registration(name, &different, "HTTP 409");
    let different_file = fs::read_to_string(different).unwrap();
    let other_key = different_file.trim_end_matches('\n');
    assert!(key != other_key);
    let world_readable = root.path().join("public.key");
    fs::write(&world_readable, &file).unwrap();
    fs::set_permissions(&world_readable, fs::Permissions::from_mode(0o644)).unwrap();
    reject_registration(name, &world_readable, "private regular file");
    let symlink = root.path().join("symlink.key");
    std::os::unix::fs::symlink(&path, &symlink).unwrap();
    reject_registration(name, &symlink, "open runner key file");
    assert!(fs::read_to_string(&path).unwrap() == file);

    instance.set_policy(
        1,
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
    );
    let issue = instance.issue(&["create", "--title", "Original run"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let first = connect_work(url, key, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    let stale_generation = generation(&first);
    let mut first = BufReader::new(first);
    let stale = frame(&mut first);
    let active = connect_work(url, key, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    let fresh_generation = generation(&active);
    assert_ne!(fresh_generation, stale_generation);
    assert_eq!(replace(url, key, stale_generation, &declaration), 409);
    let mut active = BufReader::new(active);
    let available = frame(&mut active);
    let reserve = |url: &str, key: &str, available: &Value| {
        post(
            &format!("{url}/v1/agent-launches"),
            key,
            json!({"request":Uuid::new_v4(),"available":available}),
        )
    };
    assert_eq!(reserve(url, key, &stale).status(), 503);
    assert_eq!(reserve(url, other_key, &available).status(), 403);
    let assignment: Value = reserve(url, key, &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = assignment["run_id"].as_str().unwrap();
    let run_key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        run_key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = super::declarations::claim_fixture(url, run, run_key, execution);
    let view = instance.issue(&["show", &issue]);
    post(
        &format!("{url}/v1/agents/{run}/claims/{claim}/action"),
        run_key,
        json!({"execution_id":execution,"action":"complete","body":{
            "base_version":view["version"],"workflow_revision":view["workflow_revision"],
        }}),
    )
    .error_for_status()
    .unwrap();
    post(
        &format!("{url}/v1/runs/{run}/finish"),
        run_key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(instance.history(run)["runner"], runner);
    assert_eq!(instance.history(run)["stop_pending"], true);
    drop(first);
    drop(active);

    stop_server(server);
    let restored = root.path().join("restored");
    let bundle = root.path().join("bundle");
    instance.restore_copy(&bundle, &restored);
    let mut wrong_seed = Process(
        command()
            .env("SHUNT_SERVER_SEED", "34".repeat(32))
            .args(["serve", "--listen", "127.0.0.1:0", "--deployment"])
            .arg(&restored)
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(!wrong_seed.wait_for_exit().success());

    let (server, instance) = NamedInstance::open(restored.clone(), "work", instance.owner);
    let url = instance.origin.as_str();
    assert_eq!(
        registration(register(url, &instance.owner, name, &path)),
        receipt
    );
    assert_eq!(
        connect_work(url, other_key, &declaration, WAIT).status(),
        403
    );
    let restore: Value = http()
        .get(format!("{}/v1/restore", instance.url))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let activate = || {
        post(
            &format!("{}/v1/restore", instance.url),
            &instance.owner,
            json!({"restore_id":restore["restore_id"],"original_fenced":true}),
        )
    };
    let stop = |key: &str, execution: Uuid| {
        post(
            &format!("{url}/v1/runs/{run}/ownership"),
            key,
            json!({"execution_id":execution,"observation":"stopped"}),
        )
    };
    assert_eq!(stop(other_key, execution).status(), 403);
    stop(key, Uuid::new_v4()).error_for_status().unwrap();
    assert_eq!(instance.history(run)["runner"], runner);
    assert_eq!(instance.history(run)["stop_pending"], true);
    assert_eq!(activate().status(), 409);
    stop(key, execution).error_for_status().unwrap();
    assert_eq!(instance.history(run)["stop_pending"], false);

    let next = instance.issue(&["create", "--title", "Fresh run after restore"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let quiet = connect_work(url, key, &declaration, Duration::from_millis(500))
        .error_for_status()
        .unwrap();
    super::blockers::assert_no_offer(BufReader::new(quiet));
    activate().error_for_status().unwrap();
    let mut active = BufReader::new(
        connect_work(url, key, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let available = frame(&mut active);
    let resumed: Value = reserve(url, key, &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_ne!(resumed["run_id"], run);
    assert_eq!(
        instance.history(resumed["run_id"].as_str().unwrap())["runner"],
        runner
    );
    assert!(instance.issue(&["show", &next])["claim"].is_null());
    drop(active);
    stop_server(server);

    let db = Connection::open_with_flags(
        instance.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let registry = Connection::open_with_flags(
        restored.join("registry.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let stored: (String, String, String, String, Vec<u8>) = registry
        .query_row(
            "SELECT id,name,owner,seed_id,verifier FROM deployment_runners
             JOIN deployment_runner_credentials ON runner=id CROSS JOIN deployment_meta",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        (&stored.0[..], &stored.1[..], &stored.2[..]),
        (runner, name, "alice")
    );
    let hmac = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &hex::decode(SEED).unwrap());
    let mut verifier = ring::hmac::Context::with_key(&hmac);
    verifier.update(b"shunt/runner-verifier/v2\0");
    verifier.update(Uuid::parse_str(runner).unwrap().as_bytes());
    verifier.update(&1i64.to_be_bytes());
    verifier.update(key.as_bytes());
    assert!(stored.4 == verifier.sign().as_ref());
    let seed_tag = ring::hmac::sign(&hmac, b"shunt/seed-check/v1");
    assert_eq!(
        stored.3,
        hex::encode(ring::digest::digest(
            &ring::digest::SHA256,
            seed_tag.as_ref()
        ))
    );
    for raw in [
        fs::read(instance.database()).unwrap(),
        fs::read(restored.join("registry.sqlite3")).unwrap(),
        fs::read(bundle.join("registry.sqlite3")).unwrap(),
        fs::read(
            bundle
                .join("instances")
                .join(instance.database().file_name().unwrap()),
        )
        .unwrap(),
    ] {
        assert!(
            !raw.windows(key.len())
                .any(|window| window == key.as_bytes())
        );
    }
    let actors: Vec<String> = db.prepare(
        "SELECT actor FROM activity WHERE run_id=? AND kind IN ('agent_registered','local_stop_verified') ORDER BY sequence",
    ).unwrap().query_map([run], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(actors, [runner, runner]);
}

#[test]
fn rotation_retires_runner_authority_without_losing_stop_proof_on_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = instance.origin.as_str();
    let old_path = root.path().join("original-runner.key");
    let new_path = root.path().join("replacement-runner.key");
    let receipt = registration(register(url, &instance.owner, "Rotating runner", &old_path));
    let runner = receipt["id"].as_str().unwrap();
    let old_secret = fs::read_to_string(&old_path).unwrap();
    let old = old_secret.trim();
    let declaration = instance.default_declaration();
    instance.set_policy(
        1,
        "package shunt.routing\ndestination := {\"kind\":\"agent\",\"pairs\":[{\"model\":\"local-command\",\"effort\":\"fixed\"}]}",
    );
    let issue = instance.issue(&["create", "--title", "Settle without a strike"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let active = connect_work(url, old, &declaration, WAIT)
        .error_for_status()
        .unwrap();
    let stream_generation = generation(&active);
    let mut active = BufReader::new(active);
    let available = frame(&mut active);
    let reserve = |url: &str, key: &str, available: &Value| {
        post(
            &format!("{url}/v1/agent-launches"),
            key,
            json!({"request":Uuid::new_v4(),"available":available}),
        )
    };
    let first: Value = reserve(url, old, &available)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = first["run_id"].as_str().unwrap();
    let run_key = first["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{url}/v1/runs/{run}/start"),
        run_key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    super::declarations::claim_fixture(url, run, run_key, execution);
    let rotate = || {
        command()
            .env("SHUNT_API_KEY", &instance.owner)
            .env("SHUNT_SERVER", url)
            .args([
                "runner",
                "rotate-key",
                runner,
                "--generation",
                "1",
                "--key-file",
            ])
            .arg(&new_path)
            .output()
            .unwrap()
    };
    assert_eq!(
        registration(rotate()),
        json!({"generation":2,"revoked":false})
    );
    assert_eq!(
        registration(rotate()),
        json!({"generation":2,"revoked":false})
    );
    assert_eq!(fs::read_to_string(old_path).unwrap(), old_secret);
    let new_secret = fs::read_to_string(&new_path).unwrap();
    let new = new_secret.trim();
    assert_ne!(old, new);
    let historical_receipt = http()
        .put(format!("{url}/v1/runners/{runner}/key"))
        .bearer_auth(&instance.owner)
        .json(&json!({"generation":1,"bearer":old}))
        .send()
        .unwrap();
    assert_eq!(historical_receipt.status(), 409);
    assert_eq!(fs::metadata(new_path).unwrap().mode() & 0o7777, 0o600);
    assert_eq!(replace(url, old, stream_generation, &declaration), 403);
    assert_eq!(reserve(url, old, &available).status(), 503);
    assert_eq!(connect_work(url, old, &declaration, WAIT).status(), 403);
    assert_eq!(instance.history(run)["stop_pending"], true);
    // Credential retirement fences new run requests before the instance's
    // recovery loop settles the existing claim.
    assert_eq!(
        http()
            .get(format!("{url}/v1/agents/{run}/queue"))
            .bearer_auth(run_key)
            .query(&[("execution_id", execution)])
            .send()
            .unwrap()
            .status(),
        403
    );
    wait_until(|| instance.issue(&["show", &issue])["claim"].is_null());
    let holds = |key| -> Value {
        http()
            .get(format!("{url}/v1/runner/holds"))
            .bearer_auth(key)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap()
    };
    // The retired generation retains only its own stop obligations.
    assert_eq!(holds(old), json!([run]));
    assert_eq!(holds(new), json!([]));
    drop(active);

    stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);
    let (server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let url = instance.origin.as_str();
    let observe = |key: &str, execution: Uuid, observation: &str| {
        post(
            &format!("{url}/v1/runs/{run}/ownership"),
            key,
            json!({"execution_id":execution,"observation":observation}),
        )
    };
    assert_eq!(observe(new, execution, "stopped").status(), 404);
    observe(old, Uuid::new_v4(), "stopped")
        .error_for_status()
        .unwrap();
    observe(old, execution, "live").error_for_status().unwrap();
    observe(old, execution, "exited")
        .error_for_status()
        .unwrap();
    assert_eq!(instance.history(run)["stop_pending"], true);

    let revoke = |generation| {
        http()
            .delete(format!("{url}/v1/runners/{runner}/key"))
            .bearer_auth(&instance.owner)
            .json(&json!({"generation":generation}))
            .send()
            .unwrap()
    };
    assert_eq!(revoke(1).status(), 409);
    for _ in 0..2 {
        assert_eq!(
            revoke(2)
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .unwrap(),
            json!({"generation":2,"revoked":true})
        );
    }
    assert_eq!(connect_work(url, new, &declaration, WAIT).status(), 403);
    observe(old, execution, "stopped")
        .error_for_status()
        .unwrap();
    observe(old, execution, "stopped")
        .error_for_status()
        .unwrap();
    let history = instance.history(run);
    assert_eq!(history["stop_pending"], false);
    assert_eq!(history["runner"], runner);
    stop_server(server);
}
