use super::deployment::NamedInstance;
use super::integration_key::register_actor_with;
use super::quarantine::post;
use super::transitions::Agent;
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

#[test]
fn run_key_lists_only_its_current_claims_with_a_bounded_cursor() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = &instance.owner;
    let (_, integration) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("integration.key"),
    );
    let create = |title: &str| {
        instance.issue(&["create", "--title", title])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let unclaimed = create("Unclaimed");
    let revoked = create("Revoke this claim");
    let held = create("Keep this claim");
    let later = create("Claim after the first page");
    let begin = || {
        let (stream, assignment) = instance.launch_default_agent();
        let agent = Agent::registered(&assignment);
        agent.start(origin).error_for_status().unwrap();
        (stream, agent)
    };
    let (_stream, agent) = begin();
    let claim = |issue: &str| {
        let mut candidate = None;
        wait_until(|| {
            let list: Vec<Value> = agent
                .queue(origin, &agent.key)
                .error_for_status()
                .unwrap()
                .json()
                .unwrap();
            candidate = list.into_iter().find(|row| row["issue"] == issue);
            candidate.is_some()
        });
        agent.claim(origin, &candidate.unwrap())
    };
    let list_cli = |key: &str, execution: Uuid, args: &[&str]| {
        command()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_AGENT_RUN", &agent.id)
            .env("SHUNT_AGENT_EXECUTION", execution.to_string())
            .args(["issue", "list", "--json"])
            .args(args)
            .output()
            .unwrap()
    };
    let list = |args: &[&str]| {
        let output = list_cli(&agent.key, agent.execution, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let ids = |page: &Value| {
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["issue_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(ids(&list(&["--claimed"])).is_empty());
    let normal = list(&[]);
    assert_eq!(
        ids(&normal),
        [
            unclaimed.as_str(),
            revoked.as_str(),
            held.as_str(),
            later.as_str()
        ]
    );
    assert_eq!(normal, instance.issue(&["list", "--json"]));

    // Claim in the opposite order from issue numbering.
    let held_claim = claim(&held);
    let revoked_claim = claim(&revoked);
    assert_eq!(
        ids(&list(&["--claimed"])),
        [held.as_str(), revoked.as_str()]
    );
    let first = list(&["--claimed", "--limit", "1"]);
    assert_eq!(ids(&first), [held.as_str()]);
    assert_eq!(first["items"][0]["number"], 3);
    let cursor = first["next_cursor"].as_str().unwrap();
    let other_cursor_page = list(&["--limit", "1"]);
    let other_cursor = other_cursor_page["next_cursor"].as_str().unwrap();
    assert_eq!(
        ids(&list(&["--claimed", "--cursor", cursor, "--limit", "1"])),
        [revoked.as_str()]
    );
    assert_eq!(
        ids(&list(&["--claimed", "--number", "2", "--search", "REVOKE"])),
        [revoked.as_str()]
    );
    assert!(ids(&list(&["--claimed", "--number", "1"])).is_empty());
    for args in [
        &["--cursor", cursor][..],
        &["--claimed", "--cursor", other_cursor],
        &["--claimed", "--cursor", cursor, "--number", "2"],
        &["--claimed", "--cursor", cursor, "--search", "claim"],
        &["--claimed", "--cursor", cursor, "--state", "implement"],
        &["--claimed", "--cursor", cursor, "--workflow-revision", "13"],
    ] {
        assert!(!list_cli(&agent.key, agent.execution, args).status.success());
    }

    let filtered = list(&["--claimed", "--search", "claim", "--limit", "1"]);
    assert_eq!(ids(&filtered), [held.as_str()]);
    let filtered_cursor = filtered["next_cursor"].as_str().unwrap();
    assert_eq!(
        ids(&list(&[
            "--claimed",
            "--search",
            "CLAIM",
            "--cursor",
            filtered_cursor,
            "--limit",
            "2"
        ])),
        [revoked.as_str()]
    );

    let list_api = |key: &str, scope: Option<(&str, Uuid)>, cursor: Option<&str>| {
        let endpoint = if key.starts_with("sk-shr-") {
            origin
        } else {
            url
        };
        let mut request = http()
            .get(format!("{endpoint}/v1/issues"))
            .bearer_auth(key)
            .query(&[("claimed", true)]);
        if let Some((run, execution)) = scope {
            request = request.query(&[("run_id", run), ("execution_id", &execution.to_string())]);
        }
        if let Some(cursor) = cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        request.send().unwrap().status().as_u16()
    };
    for key in [owner, RUNNER, integration.as_str()] {
        assert!(
            !list_cli(key, agent.execution, &["--claimed"])
                .status
                .success()
        );
        assert_eq!(list_api(key, Some((&agent.id, agent.execution)), None), 403);
    }
    assert_eq!(list_api(owner, None, None), 422);
    let mut edited_horizon = URL_SAFE_NO_PAD.decode(cursor).unwrap();
    let end_of_encrypted_bounds = edited_horizon.len() - 17;
    edited_horizon[end_of_encrypted_bounds] ^= 1;
    let edited_horizon = URL_SAFE_NO_PAD.encode(edited_horizon);
    assert_eq!(
        list_api(
            &agent.key,
            Some((&agent.id, agent.execution)),
            Some(&edited_horizon)
        ),
        422
    );
    assert_eq!(
        list_api(&agent.key, Some((&agent.id, Uuid::new_v4())), None),
        403
    );

    post(
        &format!("{url}/v1/issues/{revoked}/claims/{revoked_claim}/revoke"),
        owner,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    let later_claim = claim(&later);
    let continued = list(&["--claimed", "--cursor", cursor, "--limit", "1"]);
    assert!(ids(&continued).is_empty());
    assert!(continued["next_cursor"].is_null());
    assert_eq!(ids(&list(&["--claimed"])), [held.as_str(), later.as_str()]);

    let base = list(&["--claimed", "--number", "3"])["items"][0]["version"].clone();
    post(
        &format!("{origin}/v1/agents/{}/claims/{held_claim}/action", agent.id),
        &agent.key,
        json!({
            "execution_id":agent.execution,"action":"complete",
            "body":{"base_version":base, "workflow_revision":shunt::workflow::WORKFLOW_REVISION}
        }),
    )
    .error_for_status()
    .unwrap();
    assert_eq!(ids(&list(&["--claimed"])), [later.as_str()]);
    post(
        &format!("{url}/v1/issues/{later}/claims/{later_claim}/revoke"),
        owner,
        Value::Null,
    )
    .error_for_status()
    .unwrap();
    let report = json!({"process":{"status":"exited","code":0,"checkouts":[]},"usage":null});
    agent.finish(origin, &report);
    agent.stop(origin, agent.execution);

    let (_next_stream, next_agent) = begin();
    assert_eq!(
        list_api(
            &next_agent.key,
            Some((&next_agent.id, next_agent.execution)),
            Some(cursor)
        ),
        422
    );
    next_agent.finish(origin, &report);
    next_agent.stop(origin, next_agent.execution);
}
