use super::declarations::{generation, register, replace};
use super::deployment::NamedInstance;
use super::transitions::{Agent, post};
use super::*;

#[test]
fn withdrawing_a_project_pair_fences_pending_start_and_new_claims() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    instance.configure_fixed_runner();
    let url = &instance.url;
    let origin = &instance.origin;
    let create = |title: &str| {
        instance.issue(&["create", "--title", title])["issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let first = create("finish a claim after withdrawing its pair");
    let spare = create("do not take a fresh claim after withdrawal");

    let set_pair = |revision, allowed| {
        let pairs = if allowed {
            json!([{"model":"local-command","effort":"fixed"}])
        } else {
            json!([])
        };
        let result: Value = http()
            .put(format!(
                "{url}/v1/projects/default/states/{}/agent-pairs",
                WorkflowStateId::IMPLEMENT.as_str()
            ))
            .bearer_auth(&instance.owner)
            .json(&json!({"base_revision":revision,"pairs":pairs}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(result["revision"], revision + 1);
        assert_eq!(result["pairs"], pairs);
    };
    let pair_refused = |response: reqwest::blocking::Response, message| {
        assert_eq!(response.status(), 503);
        assert_eq!(response.text().unwrap(), message);
    };
    let mut stream = instance.availability(RUNNER, WAIT);
    let runner_generation = generation(stream.get_ref());
    let offer = frame(&mut stream);
    let request = Uuid::new_v4();
    set_pair(1, false);
    pair_refused(
        register(origin, request, &offer),
        "offered model and effort pair is no longer allowed",
    );
    let active: Value = http()
        .get(format!("{url}/v1/agents"))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(active, json!([]));

    set_pair(2, true);
    let assignment: Value = register(origin, request, &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = Agent::registered(&assignment);
    assert_eq!(assignment["model"], "local-command");
    assert_eq!(assignment["effort"], "fixed");

    let declare_harness = |sequence, harness| {
        let mut declaration = instance.default_declaration();
        declaration["sequence"] = json!(sequence);
        declaration["groups"][0]["pairs"][0]["harness"] = json!(harness);
        assert_eq!(
            replace(origin, RUNNER, runner_generation, &declaration),
            204
        );
    };
    declare_harness(2, "other-harness");
    pair_refused(
        run.start(origin),
        "frozen runner capability is currently unavailable",
    );
    assert_eq!(instance.history(&run.id)["harness"], "local-command");
    declare_harness(3, "local-command");

    set_pair(3, false);
    pair_refused(
        run.start(origin),
        "frozen runner capability is currently unavailable",
    );
    let pending = instance.history(&run.id);
    assert!(pending["activity_cutoff"].is_null());
    assert_eq!(pending["claims"], json!([]));

    set_pair(4, true);
    run.start(origin).error_for_status().unwrap();
    let mut queue = Vec::<Value>::new();
    wait_until_named("both issues are routed to the admitted run", || {
        queue = run
            .queue(origin, &run.key)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        [&first, &spare]
            .into_iter()
            .all(|id| queue.iter().any(|row| row["issue"] == id.as_str()))
    });
    let request_for = |issue: &str| {
        json!({
            "execution_id":run.execution,"request":Uuid::new_v4(),
            "candidate":queue.iter().find(|row| row["issue"] == issue).unwrap(),
        })
    };
    let first_request = request_for(&first);
    let spare_request = request_for(&spare);
    let claim = |request: &Value| {
        post(
            &format!("{origin}/v1/agents/{}/claims", run.id),
            &run.key,
            request.clone(),
        )
    };
    let held: String = claim(&first_request)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let spare_before = instance.issue(&["show", &spare]);

    declare_harness(4, "other-harness");
    pair_refused(
        claim(&spare_request),
        "frozen runner capability is currently unavailable",
    );
    assert_eq!(
        claim(&first_request)
            .error_for_status()
            .unwrap()
            .json::<String>()
            .unwrap(),
        held
    );
    set_pair(5, false);
    assert_eq!(
        run.queue(origin, &run.key)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap(),
        json!([])
    );
    pair_refused(
        claim(&spare_request),
        "frozen runner capability is currently unavailable",
    );
    assert_eq!(
        claim(&first_request)
            .error_for_status()
            .unwrap()
            .json::<String>()
            .unwrap(),
        held
    );
    let spare_after = instance.issue(&["show", &spare]);
    assert_eq!(spare_after["version"], spare_before["version"]);
    assert!(spare_after["claim"].is_null());

    // The replacement harness stays declared while the old claim completes.
    let current = instance.issue(&["show", &first]);
    run.action(
        origin,
        &held,
        "complete",
        current["version"].as_i64().unwrap(),
        current["workflow_revision"]
            .as_u64()
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .error_for_status()
    .unwrap();
    let settled = run.finish(
        origin,
        &json!({"process":{"status":"exited","code":0,"checkouts":[]}}),
    );
    assert_eq!(settled["outcome"], "progress");
    run.stop(origin, run.execution);
    let finished = instance.history(&run.id);
    assert_eq!(finished["harness"], "local-command");
    assert_eq!(finished["stop_pending"], false);
    assert_eq!(finished["claims"].as_array().unwrap().len(), 1);
    assert_eq!(finished["claims"][0]["outcome"], "transitioned");
    assert_eq!(
        instance.issue(&["show", &first])["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
}
