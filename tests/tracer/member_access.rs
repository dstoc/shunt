use super::blockers::new_issue;
use super::declarations::{claim_fixture, connect_work, install_agent_policy};
use super::restore::restore_copy;
use super::*;
use reqwest::{StatusCode, blocking::Response};

fn get(url: &str, key: &str) -> Response {
    http().get(url).bearer_auth(key).send().unwrap()
}

fn post(url: &str, key: &str, body: Value) -> Response {
    http()
        .post(url)
        .bearer_auth(key)
        .json(&body)
        .send()
        .unwrap()
}

fn json_ok(response: Response) -> Value {
    response.error_for_status().unwrap().json().unwrap()
}

fn cli(url: &str, key: &str, args: &[&str]) -> Value {
    let output = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", key)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn membership_keeps_personal_pickup_private_and_preserves_held_stops() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let owner_issue = new_issue(&url, "owner's pre-sharing work");
    let path = f.root.path().join("member.key");
    let proof = cli(
        "not-a-url",
        "not-a-key",
        &["member", "key", "--key-file", path.to_str().unwrap()],
    );
    let member = fs::read_to_string(&path).unwrap().trim().to_owned();
    let fingerprint = proof["fingerprint"].as_str().unwrap();
    let grant = [
        "member",
        "grant",
        "team-member",
        "--fingerprint",
        fingerprint,
    ];
    let enrolled = cli(&url, USER, &grant);
    assert_eq!(enrolled, json!({"id":"team-member","active":true}));
    assert_eq!(cli(&url, USER, &grant), enrolled);
    assert_eq!(
        get(&format!("{url}/v1/members"), &member).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&format!("{url}/v1/policy"), &member).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&format!("{url}/v1/restore"), &member).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get(&format!("{url}/v1/issues/{owner_issue}"), fingerprint).status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        json_ok(get(&format!("{url}/v1/issues/{owner_issue}"), &member))["title"],
        "owner's pre-sharing work"
    );

    let request = json!({"title":"member's work","request_id":Uuid::new_v4()});
    let created = json_ok(post(&format!("{url}/v1/issues"), &member, request.clone()));
    let member_issue = created["issue_id"].as_str().unwrap();
    assert_eq!(
        json_ok(post(&format!("{url}/v1/issues"), &member, request.clone())),
        created
    );
    assert_eq!(
        post(&format!("{url}/v1/issues"), USER, request).status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        cli(&url, &member, &["issue", "consent", member_issue])["allowed"],
        true
    );
    assert_eq!(
        cli(&url, USER, &["issue", "consent", member_issue])["allowed"],
        false
    );

    let runner = format!("sk-shn-{}", "ab".repeat(32));
    let register = json_ok(post(
        &format!("{url}/v1/runners"),
        &member,
        json!({
            "name":"fixture runner","bearer":runner
        }),
    ));
    let runner_id = register["id"].as_str().unwrap();
    let pickup = format!("{url}/v1/runners/{runner_id}/pickup");
    assert_eq!(get(&pickup, USER).status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&pickup, &member).status(), StatusCode::OK);

    let paused = cli(&url, &member, &["project", "pause", "--base-revision", "1"]);
    assert_eq!(paused["paused"], true);
    let resumed = cli(
        &url,
        &member,
        &["project", "resume", "--base-revision", "2"],
    );
    assert_eq!(resumed["paused"], false);

    let workflow = paused["default_workflow_id"].as_str().unwrap();
    let graph = json_ok(get(&format!("{url}/v1/workflows/{workflow}"), &member));
    let sibling = post(
        &format!("{url}/v1/projects"),
        &member,
        json!({
            "id":"ops","name":"Operations","workflow_id":workflow,"workflow_revision":graph["revision"]
        }),
    );
    assert!(sibling.status().is_success(), "{}", sibling.text().unwrap());
    assert_eq!(
        cli(
            &url,
            &member,
            &[
                "--project",
                "ops",
                "project",
                "pause",
                "--base-revision",
                "1"
            ]
        )["paused"],
        true
    );
    let sibling_issue = json_ok(post(
        &format!("{url}/v1/projects/ops/issues"),
        &member,
        json!({"title":"shared blocker","request_id":Uuid::new_v4()}),
    ));
    let sibling_issue = sibling_issue["issue_id"].as_str().unwrap();
    for action in ["block", "unblock"] {
        let out = command()
            .env("SHUNT_SERVER", &url)
            .env("SHUNT_API_KEY", &member)
            .args(["issue", action, sibling_issue, &owner_issue])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(
        cli(
            &url,
            &member,
            &[
                "--project",
                "ops",
                "project",
                "archive",
                "--base-revision",
                "1"
            ]
        )["archived"],
        true
    );

    let artifact_path = f.root.path().join("member-artifact.txt");
    fs::write(&artifact_path, b"shared evidence").unwrap();
    let receipt = cli(
        &url,
        &member,
        &[
            "artifact",
            "attach",
            member_issue,
            "evidence",
            "--file",
            artifact_path.to_str().unwrap(),
            "--base-version",
            "1",
        ],
    );
    assert_eq!(
        cli(
            &url,
            USER,
            &["artifact", "current", member_issue, "evidence"]
        )["version_id"],
        receipt["version_id"]
    );

    let declaration =
        serde_json::to_value(shunt::runner_declaration::Declaration::local_command()).unwrap();
    install_agent_policy(&url);
    let launch = |runner: &str, expected: &str| {
        let mut stream = BufReader::new(
            connect_work(&url, runner, &declaration, WAIT)
                .error_for_status()
                .unwrap(),
        );
        let offer = frame(&mut stream);
        let run = json_ok(post(
            &format!("{url}/v1/agent-launches"),
            runner,
            json!({"request":Uuid::new_v4(),"available":offer}),
        ));
        let id = run["run_id"].as_str().unwrap().to_owned();
        let key = run["run_key"].as_str().unwrap().to_owned();
        let execution = Uuid::new_v4();
        assert_eq!(
            post(
                &format!("{url}/v1/runs/{id}/start"),
                &key,
                json!({"execution_id":execution})
            )
            .status(),
            204
        );
        let queue = json_ok(get(
            &format!("{url}/v1/agents/{id}/queue?execution_id={execution}"),
            &key,
        ));
        assert_eq!(queue.as_array().unwrap().len(), 1);
        assert_eq!(queue[0]["issue"], expected);
        claim_fixture(&url, &id, &key, execution);
        (stream, id, key, execution)
    };
    let (owner_stream, owner_run, _, owner_execution) = launch(RUNNER, &owner_issue);
    let (member_stream, member_run, member_run_key, member_execution) =
        launch(&runner, member_issue);
    let history = |id: &str| format!("{url}/v1/agents/{id}");
    assert_eq!(
        get(&history(&member_run), USER).status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&history(&owner_run), &member).status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&history(&member_run), &member).status(), StatusCode::OK);
    assert_eq!(
        get(
            &format!("{url}/v1/issues/{member_issue}/runs/{member_run}/usage"),
            USER
        )
        .status(),
        StatusCode::NOT_FOUND
    );

    let issue_history = format!("{url}/v1/issues/{member_issue}/runs/{member_run}");
    assert_eq!(get(&issue_history, USER).status(), StatusCode::NOT_FOUND);
    assert_eq!(
        json_ok(get(&issue_history, &member))["issue_id"],
        member_issue
    );
    assert_eq!(
        get(&format!("{issue_history}/usage"), &member).status(),
        StatusCode::OK
    );

    let version = cli(&url, &member, &["issue", "consent", member_issue])["version"].to_string();
    let deny = [
        "issue",
        "consent",
        member_issue,
        "--deny",
        "--base-version",
        &version,
    ];
    let revoked = cli(&url, &member, &deny);
    assert_eq!(revoked["allowed"], false);
    assert_eq!(cli(&url, &member, &deny), revoked);
    assert_eq!(
        json_ok(get(&history(&member_run), &member))["claims"][0]["outcome"],
        "revoked"
    );
    assert!(json_ok(get(&history(&owner_run), USER))["claims"][0]["outcome"].is_null());
    let watch_url = format!("{url}/v1/issues/{owner_issue}/activity?snapshot=true");
    let watch = http()
        .get(&watch_url)
        .bearer_auth(&member)
        .timeout(WAIT)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut watch = BufReader::new(watch);
    assert_eq!(frame(&mut watch)["type"], "snapshot");

    assert_eq!(
        cli(&url, USER, &["member", "revoke", "team-member"]),
        json!({"id":"team-member","active":false})
    );
    assert_eq!(
        get(
            &format!("{url}/v1/agents/{member_run}/queue?execution_id={member_execution}"),
            &member_run_key
        )
        .status(),
        StatusCode::FORBIDDEN
    );
    let mut after_revocation = String::new();
    std::io::Read::read_to_string(&mut watch, &mut after_revocation).unwrap();
    assert!(
        !after_revocation.contains("data:"),
        "revoked member received activity"
    );
    assert_eq!(get(&watch_url, &member).status(), StatusCode::FORBIDDEN);
    drop(owner_stream);
    drop(member_stream);

    let restored = restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    let holds = format!("{url}/v1/runner/holds");
    assert_eq!(json_ok(get(&holds, &runner)), json!([member_run]));
    assert_eq!(json_ok(get(&holds, RUNNER)), json!([owner_run]));
    assert_eq!(
        get(&format!("{url}/v1/issues/{member_issue}"), &member).status(),
        StatusCode::FORBIDDEN
    );
    let stop = |id: &str, bearer: &str, execution_id| {
        post(
            &format!("{url}/v1/runs/{id}/ownership"),
            bearer,
            json!({"execution_id":execution_id,"observation":"stopped"}),
        )
        .error_for_status()
        .unwrap();
    };
    stop(&member_run, RUNNER, member_execution);
    assert_eq!(json_ok(get(&holds, &runner)), json!([member_run]));
    stop(&member_run, &runner, member_execution);
    assert_eq!(json_ok(get(&holds, &runner)), json!([]));
    assert_eq!(json_ok(get(&holds, RUNNER)), json!([owner_run]));
    stop(&owner_run, RUNNER, owner_execution);
    assert_eq!(json_ok(get(&holds, RUNNER)), json!([]));
}

#[test]
fn owner_can_withdraw_snapshot_membership_before_activating_a_held_copy() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let issue = new_issue(&url, "pre-backup issue");
    let path = f.root.path().join("older-member.key");
    let proof = cli(
        "not-a-url",
        "not-a-key",
        &["member", "key", "--key-file", path.to_str().unwrap()],
    );
    let member = fs::read_to_string(path).unwrap().trim().to_owned();
    let fingerprint = proof["fingerprint"].as_str().unwrap();
    cli(
        &url,
        USER,
        &[
            "member",
            "grant",
            "snapshot-member",
            "--fingerprint",
            fingerprint,
        ],
    );
    let restored = restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let (_server, url) = f.server("");
    assert!(json_ok(get(&format!("{url}/v1/restore"), USER))["restore_id"].is_string());
    assert_eq!(
        get(&format!("{url}/v1/issues/{issue}"), &member).status(),
        StatusCode::OK
    );
    let revoked = cli(&url, USER, &["member", "revoke", "snapshot-member"]);
    assert_eq!(revoked["active"], false);
    assert_eq!(
        get(&format!("{url}/v1/issues/{issue}"), &member).status(),
        StatusCode::FORBIDDEN
    );
    assert!(json_ok(get(&format!("{url}/v1/restore"), USER))["restore_id"].is_string());
}

#[test]
fn named_keys_rotate_and_revoke_without_changing_member_attribution() {
    let mut f = Fixture::new();
    let (server, url) = f.server("");
    let create = |name: &str| {
        let path = f.root.path().join(format!("{name}.key"));
        let proof = cli(
            "",
            "",
            &["member", "key", "--key-file", path.to_str().unwrap()],
        );
        let key = fs::read_to_string(&path).unwrap().trim().to_owned();
        (key, proof["fingerprint"].as_str().unwrap().to_owned())
    };
    let (alice, alice_proof) = create("alice");
    let (bob, bob_proof) = create("bob");
    for (name, proof) in [("alice", &alice_proof), ("bob", &bob_proof)] {
        cli(
            &url,
            USER,
            &["member", "grant", name, "--fingerprint", proof],
        );
    }
    let list_url = format!("{url}/v1/member-keys");
    assert_eq!(get(&list_url, USER).status(), StatusCode::FORBIDDEN);
    let list = || json_ok(get(&list_url, &alice));
    assert_eq!(
        list(),
        json!([{"name":"default","generation":1,"revoked":false,"current":true}])
    );
    let revoke = |url: &str, key: &str, name: &str, generation: i64| {
        http()
            .delete(format!("{url}/v1/member-keys/{name}"))
            .bearer_auth(key)
            .json(&json!({"generation":generation}))
            .send()
            .unwrap()
    };
    assert_eq!(
        revoke(&url, &alice, "default", 1).status(),
        StatusCode::CONFLICT
    );

    let laptop = f.root.path().join("laptop.key");
    let laptop_args = [
        "member",
        "keys",
        "add",
        "laptop",
        "--key-file",
        laptop.to_str().unwrap(),
    ];
    let laptop_receipt = cli(&url, &alice, &laptop_args);
    assert_eq!(
        laptop_receipt,
        json!({"name":"laptop","generation":1,"revoked":false,"current":false})
    );
    assert_eq!(cli(&url, &alice, &laptop_args), laptop_receipt);
    let laptop = fs::read_to_string(laptop).unwrap().trim().to_owned();
    assert_eq!(
        get(&list_url, &bob)
            .json::<Value>()
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        revoke(&url, &bob, "laptop", 1).status(),
        StatusCode::NOT_FOUND
    );
    let issue = json_ok(post(
        &format!("{url}/v1/issues"),
        &laptop,
        json!({"title":"Still Alice’s issue","request_id":Uuid::new_v4()}),
    ));

    let watch_url = format!(
        "{url}/v1/issues/{}/activity?snapshot=true",
        issue["issue_id"].as_str().unwrap()
    );
    let watch = http()
        .get(&watch_url)
        .bearer_auth(&laptop)
        .timeout(WAIT)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut watch = BufReader::new(watch);
    assert_eq!(frame(&mut watch)["type"], "snapshot");
    let survivor = http()
        .get(&watch_url)
        .bearer_auth(&alice)
        .timeout(WAIT)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut survivor = BufReader::new(survivor);
    assert_eq!(frame(&mut survivor)["type"], "snapshot");
    let next_file = f.root.path().join("latest.key");
    let rotate = [
        "member",
        "keys",
        "rotate",
        "laptop",
        "--generation",
        "1",
        "--key-file",
        next_file.to_str().unwrap(),
    ];
    assert_eq!(cli(&url, &laptop, &rotate)["generation"], 2);
    let mut after_rotation = String::new();
    std::io::Read::read_to_string(&mut watch, &mut after_rotation).unwrap();
    assert!(!after_rotation.contains("data:"));
    let next = fs::read_to_string(&next_file).unwrap().trim().to_owned();
    assert_eq!(get(&list_url, &laptop).status(), StatusCode::FORBIDDEN);
    assert_eq!(
        cli(&url, &next, &rotate),
        json!({"name":"laptop","generation":2,"revoked":false,"current":true})
    );
    assert_eq!(
        revoke(&url, &alice, "laptop", 1).status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        json_ok(get(
            &format!("{url}/v1/issues/{}", issue["issue_id"].as_str().unwrap()),
            &next
        ))["title"],
        "Still Alice’s issue"
    );

    cli(
        &url,
        &next,
        &[
            "issue",
            "comment",
            issue["issue_id"].as_str().unwrap(),
            "--blind",
            "--body",
            "Same member, new key",
        ],
    );
    assert_eq!(frame(&mut survivor)["type"], "tail");
    drop(survivor);

    let restored = restore_copy(&f, server);
    f.db = restored.join("shunt.sqlite");
    let (server, url) = f.server("");
    let list_url = format!("{url}/v1/member-keys");
    assert_eq!(get(&list_url, &laptop).status(), StatusCode::FORBIDDEN);
    assert_eq!(
        post(
            &format!("{list_url}/blocked"),
            &next,
            json!({"fingerprint":"12".repeat(32)})
        )
        .status(),
        StatusCode::CONFLICT
    );
    assert!(
        json_ok(revoke(&url, &next, "default", 1))["revoked"]
            .as_bool()
            .unwrap()
    );
    assert_eq!(get(&list_url, &alice).status(), StatusCode::FORBIDDEN);
    assert_eq!(
        revoke(&url, &next, "laptop", 2).status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        cli(&url, USER, &["member", "revoke", "alice"])["active"],
        false
    );
    assert_eq!(get(&list_url, &next).status(), StatusCode::FORBIDDEN);
    assert_eq!(get(&list_url, &bob).status(), StatusCode::OK);
    super::restore::stop_server(server);
    let db = rusqlite::Connection::open(&f.db).unwrap();
    let events: Vec<(String, String, i64, String, i64)> = db.prepare(
        "SELECT e.kind,a.name,a.generation,t.name,t.generation FROM member_key_events e
         JOIN member_credentials a ON a.locator=e.actor JOIN member_credentials t ON t.locator=e.target
         ORDER BY e.sequence"
    ).unwrap().query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))
        .unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(
        events,
        [
            ("add".into(), "default".into(), 1, "laptop".into(), 1),
            ("rotate".into(), "laptop".into(), 1, "laptop".into(), 2),
            ("revoke".into(), "laptop".into(), 2, "default".into(), 1),
        ]
    );
}
