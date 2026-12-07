use super::declarations::{connect_work, generation, replace};
use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::restore::stop_server;
use super::transitions::post;
use super::*;
use std::io::Read as _;

#[test]
fn private_runner_activity_follows_each_owner_through_restart_and_restore() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = NamedInstance::start(root.path(), "work");
    let url = instance.origin.as_str();
    instance.configure_fixed_runner();
    let (_, external) = register_actor_with(
        instance.instance_cli(),
        &instance.url,
        &instance.owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let key_path = root.path().join("member.key");
    let key_args = ["member", "key", "--key-file", key_path.to_str().unwrap()];
    let result = command().args(key_args).output().unwrap();
    assert!(result.status.success(), "{result:?}");
    let proof: Value = serde_json::from_slice(&result.stdout).unwrap();
    let member = fs::read_to_string(key_path).unwrap().trim().to_owned();
    post(
        &format!("{}/v1/members", instance.url),
        &instance.owner,
        json!({"id":"team-member","fingerprint":proof["fingerprint"]}),
    )
    .error_for_status()
    .unwrap();
    let get =
        |url: &str, path: &str, key: &str| http().get(format!("{url}{path}")).bearer_auth(key);
    let member_runner = format!("sk-shn-{}", "ab".repeat(32));
    let registered: Value = post(
        &format!("{url}/v1/runners"),
        &member,
        json!({"name":"member fixture runner","bearer":member_runner}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let runner_list: Value = get(url, "/v1/runners", &instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let owner_id = runner_list[0]["id"].as_str().unwrap();
    let member_id = registered["id"].as_str().unwrap();
    let path = "/v1/runners/activity";
    let list = |url: &str, key: &str, after: Option<&str>| {
        let mut request = get(url, path, key);
        if let Some(cursor) = after {
            request = request.query(&[("after", cursor)]);
        }
        request.send().unwrap()
    };
    let page = |url: &str, key: &str, after| {
        let result = list(url, key, after).error_for_status().unwrap();
        assert_eq!(result.headers()["cache-control"], "no-store");
        result.json::<Value>().unwrap()
    };
    let kinds = |page: &Value, runner: &str, start: i64| {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, event)| {
                assert_eq!(event["sequence"], start + i as i64);
                assert!(event["timestamp"].as_i64().is_some_and(|at| at > 0));
                assert_eq!(event["runner_id"], runner);
                assert_eq!(event.as_object().unwrap().len(), 4);
                event["kind"].as_str().unwrap().to_owned()
            })
            .collect::<Vec<_>>()
    };
    for key in [RUNNER, external.as_str(), "sk-shr-invalid"] {
        assert_eq!(list(url, key, None).status(), 403);
    }
    assert_eq!(page(url, &instance.owner, None)["events"], json!([]));

    let declaration = |sequence, pairs| {
        let mut value = declarations::declaration(sequence, "local", pairs);
        value["enabled_agents"] = json!([instance.default_scope()]);
        value
    };
    let initial = declaration(1, &[("local-command", "fixed"), ("fixture", "high")][..]);
    let owner = connect_work(url, RUNNER, &initial, WAIT)
        .error_for_status()
        .unwrap();
    let owner_generation = generation(&owner);
    let member_stream = connect_work(url, &member_runner, &initial, WAIT)
        .error_for_status()
        .unwrap();

    let owner_open = page(url, &instance.owner, None);
    let member_open = page(url, &member, None);
    assert_eq!(kinds(&owner_open, owner_id, 1), ["connected"]);
    assert_eq!(kinds(&member_open, member_id, 1), ["connected"]);
    let owner_cursor = owner_open["next_cursor"].as_str().unwrap();
    let member_cursor = member_open["next_cursor"].as_str().unwrap();
    assert_ne!(owner_cursor, member_cursor);
    assert_eq!(
        list(url, &instance.owner, Some(member_cursor)).status(),
        422
    );
    assert_eq!(list(url, &member, Some(owner_cursor)).status(), 422);

    let pickup = |url: &str, base, paused| {
        http()
            .put(format!("{url}/v1/runners/{owner_id}/pickup"))
            .bearer_auth(&instance.owner)
            .json(&json!({"base_revision":base,"paused":paused}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    assert_eq!(pickup(url, 1, true), json!({"paused":true,"revision":2}));
    assert_eq!(pickup(url, 1, true), json!({"paused":true,"revision":2}));
    assert_eq!(pickup(url, 2, false), json!({"paused":false,"revision":3}));

    let equivalent = declaration(2, &[("fixture", "high"), ("local-command", "fixed")][..]);
    assert_eq!(replace(url, RUNNER, owner_generation, &equivalent), 204);
    let changed = declaration(3, &[("local-command", "fixed")][..]);
    assert_eq!(replace(url, RUNNER, owner_generation, &changed), 204);
    assert_eq!(replace(url, RUNNER, owner_generation, &changed), 409);
    let replacement = connect_work(url, RUNNER, &changed, WAIT)
        .error_for_status()
        .unwrap();
    assert_ne!(generation(&replacement), owner_generation);
    let mut superseded = String::new();
    BufReader::new(owner)
        .read_to_string(&mut superseded)
        .unwrap();
    assert!(superseded.contains("superseded"));
    let changes = page(url, &instance.owner, Some(owner_cursor));
    assert_eq!(
        kinds(&changes, owner_id, 2),
        ["pickup_paused", "pickup_resumed", "capabilities_changed"]
    );
    assert_eq!(changes["more"], false);
    assert_eq!(page(url, &member, Some(member_cursor))["events"], json!([]));

    let mut cooldown = changed;
    cooldown["sequence"] = json!(4);
    cooldown["backoff_seconds"] = json!(3600);
    assert_eq!(
        replace(url, RUNNER, generation(&replacement), &cooldown),
        204
    );
    let pickup_path = format!("/v1/runners/{owner_id}/pickup");
    let own_status: Value = get(url, &pickup_path, &instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(own_status["backoff_until"].as_i64().unwrap() > 0);
    let cli_status = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", &instance.owner)
        .args(["runner", "show", owner_id])
        .output()
        .unwrap();
    assert!(cli_status.status.success(), "{cli_status:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&cli_status.stdout).unwrap(),
        own_status
    );
    assert_eq!(
        get(url, &pickup_path, &member).send().unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(url, &pickup_path, RUNNER).send().unwrap().status(),
        reqwest::StatusCode::FORBIDDEN
    );

    drop(replacement);
    let last = changes["next_cursor"].as_str().unwrap();
    wait_until_named("runner disconnect is recorded", || {
        kinds(&page(url, &instance.owner, Some(last)), owner_id, 5) == ["disconnected"]
    });
    let disconnect = page(url, &instance.owner, Some(last));
    let owner_cursor = disconnect["next_cursor"].as_str().unwrap();

    // Abrupt process shutdown with a live member runner must be accounted for
    // once, while preserving the same database and original resume positions.
    drop(server);
    drop(member_stream);
    let (server, instance) = instance.reopen();
    let url = instance.origin.as_str();
    let recovered = page(url, &member, Some(member_cursor));
    assert_eq!(kinds(&recovered, member_id, 2), ["disconnected"]);
    assert_eq!(
        page(url, &instance.owner, Some(owner_cursor))["events"],
        json!([])
    );
    let owner_via_cli = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", &instance.owner)
        .args(["runner", "activity", "--after", last])
        .output()
        .unwrap();
    assert!(owner_via_cli.status.success(), "{owner_via_cli:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&owner_via_cli.stdout).unwrap(),
        disconnect
    );
    stop_server(server);
    let restored = root.path().join("restored");
    instance.restore_copy(&root.path().join("bundle"), &restored);

    let source = Connection::open(instance.database()).unwrap();
    let leaked: i64 = source
        .query_row(
            "SELECT count(*) FROM activity WHERE kind IN
         ('connected','disconnected','pickup_paused','pickup_resumed','capabilities_changed')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaked, 0);
    drop(source);
    let (_server, instance) = NamedInstance::open(restored, "work", instance.owner);
    let url = instance.origin.as_str();
    let restored_pickup: Value = get(url, &pickup_path, &instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(
        restored_pickup,
        json!({"paused":false,"revision":3,"backoff_until":null})
    );
    assert_eq!(list(url, &instance.owner, Some(owner_cursor)).status(), 422);
    let stale_cli = command()
        .env("SHUNT_SERVER", url)
        .env("SHUNT_API_KEY", &instance.owner)
        .args(["runner", "activity", "--after", owner_cursor])
        .output()
        .unwrap();
    assert!(!stale_cli.status.success() && stale_cli.stdout.is_empty());
    let message = String::from_utf8_lossy(&stale_cli.stderr);
    assert!(message.contains("Omit --after") && !message.contains(owner_cursor));
    assert_eq!(list(url, &member, Some(member_cursor)).status(), 422);
    assert_eq!(
        page(url, &instance.owner, None)["events"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        kinds(&page(url, &member, None), member_id, 1),
        ["connected", "disconnected"]
    );
}
