use super::blockers::issue_activity_as;
use super::deployment::NamedInstance;
use super::integration_key::{grant_actor_projects_with, register_actor_with};
use super::quarantine::post;
use super::*;

#[test]
fn member_edits_labels_without_disturbing_a_live_claim() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    let owner = instance.owner.as_str();
    let (_, actor) = register_actor_with(
        instance.instance_cli(),
        url,
        owner,
        "tracer",
        &root.path().join("actor.key"),
    );
    grant_actor_projects_with(url, owner, "tracer", &["default"]);
    let created = instance.issue(&["create", "--title", "labelled fixture"]);
    let issue = created["issue_id"].as_str().unwrap();
    instance.configure_fixed_runner();
    let (_stream, offer) = instance.launch_default_agent();
    let run = offer["run_id"].as_str().unwrap();
    let key = offer["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = declarations::claim_fixture(origin, run, key, execution);
    let before = instance.issue(&["show", issue]);
    assert_eq!(before["claim"]["id"], claim);
    let version = before["version"].as_i64().unwrap();
    let path = format!("{url}/v1/projects/default/issues/{issue}/labels");
    let list = |path: &str, key: &str| http().get(path).bearer_auth(key).send().unwrap();
    let patch = |key: &str, base: i64, operation: &str, label: &str| {
        http()
            .patch(&path)
            .bearer_auth(key)
            .json(&json!({"base_version":base,"operation":operation,"label":label}))
            .send()
            .unwrap()
    };
    for key in [RUNNER, &actor, key] {
        assert_eq!(list(&path, key).status(), 403);
        assert_eq!(patch(key, version, "add", "label").status(), 403);
    }
    for project in ["unknown", "auto"] {
        let path = format!("{url}/v1/projects/{project}/issues/{issue}/labels");
        assert_eq!(list(&path, owner).status(), 404);
    }

    let ref_by_number = format!("work/default/{}", before["number"]);
    let output = |args: &[&str]| {
        let response = instance
            .cli()
            .env_remove("SHUNT_PROJECT")
            .args(["issue", "label"])
            .args(args)
            .output()
            .unwrap();
        assert!(response.status.success(), "{response:?}");
        serde_json::from_slice::<Value>(&response.stdout).unwrap()
    };
    assert_eq!(
        output(&["list", &ref_by_number]),
        json!({"version":version,"labels":[]})
    );
    assert_eq!(
        output(&[
            "add",
            &ref_by_number,
            "Manual check",
            "--base-version",
            &version.to_string(),
        ]),
        json!({"version":version + 1,"labels":["Manual check"]})
    );
    assert_eq!(patch(owner, version, "add", "Manual check").status(), 409);
    assert_eq!(
        patch(owner, version + 1, "add", "Manual check")
            .json::<Value>()
            .unwrap(),
        json!({"version":version + 1,"labels":["Manual check"]})
    );
    assert_eq!(
        patch(owner, version + 1, "remove", "manual check")
            .json::<Value>()
            .unwrap(),
        json!({"version":version + 1,"labels":["Manual check"]})
    );
    let after = instance.issue(&["show", issue]);
    assert_eq!(after["version"], version + 1);
    for field in ["claim", "state_entry_version", "strikes", "status"] {
        assert_eq!(after[field], before[field], "{field}");
    }

    assert_eq!(
        output(&[
            "remove",
            &ref_by_number,
            "Manual check",
            "--base-version",
            &(version + 1).to_string(),
        ]),
        json!({"version":version + 2,"labels":[]})
    );
    let events = issue_activity_as(url, issue, 0, &actor);
    let edits: Vec<_> = events
        .iter()
        .filter(|event| event["kind"].as_str().unwrap().starts_with("issue_labels_"))
        .collect();
    assert_eq!(edits.len(), 2);
    for (event, (kind, observed)) in edits.into_iter().zip([
        ("issue_labels_added", version + 1),
        ("issue_labels_removed", version + 2),
    ]) {
        assert_eq!(event["kind"], kind);
        assert_eq!(event["actor"], "user");
        assert_eq!(event["issue_version"], observed);
        assert!(event["run_id"].is_null());
        assert!(!event.to_string().contains("Manual check"));
    }
}

#[test]
fn sibling_label_changes_the_current_human_action_route() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let owner = instance.owner.as_str();
    let workflow = Uuid::new_v4();
    let active = Uuid::new_v4();
    let done = Uuid::new_v4();
    let graph = json!({
        "id":workflow,"name":"Human review fixture","description":null,
        "initial_state_id":active,
        "states":[
            {"id":active,"name":"Check","position":0,"category":"active"},
            {"id":done,"name":"Done","position":1,"category":"terminal"}],
        "transitions":[{
             "id":Uuid::new_v4(),"action":"complete","source_state_id":active,
             "destination_state_id":done,"actors":[{"kind":"user"}],"requirements":[]
        }]
    });
    let published: Value = post(&format!("{url}/v1/workflows"), owner, graph)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let get = |path: &str| {
        http()
            .get(format!("{url}{path}"))
            .bearer_auth(owner)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let graph_revision = get(&format!("/v1/workflows/{workflow}"))["revision"].clone();
    assert_eq!(graph_revision, published["revision"]);
    post(
        &format!("{url}/v1/projects"),
        owner,
        json!({"id":"ops","name":"Operations","workflow_id":workflow,"workflow_revision":graph_revision}),
    )
    .error_for_status()
    .unwrap();
    for project in ["default", "ops"] {
        post(
            &format!("{url}/v1/projects/{project}/issues"),
            owner,
            json!({"title":"Check issue","request_id":Uuid::new_v4(),"workflow_id":workflow}),
        )
        .error_for_status()
        .unwrap();
    }
    instance.set_policy(
        1,
        r#"package shunt.routing
manual_check if "manual-check" in input.issue.labels
destination := {"kind":"any_user"} if manual_check
destination := {"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]} if not manual_check"#,
    );
    let actions = |project| get(&format!("/v1/projects/{project}/issues/1/workflow"));
    let set = |operation, version: i64| {
        http()
            .patch(format!("{url}/v1/projects/ops/issues/1/labels"))
            .bearer_auth(owner)
            .json(&json!({"operation":operation,"label":"manual-check","base_version":version}))
            .send()
            .unwrap()
    };
    let take = |revision: &Value, version: i64| {
        post(
            &format!("{url}/v1/projects/ops/issues/1/transition/complete"),
            owner,
            json!({"base_version":version,"workflow_revision":revision,"evidence_versions":[]}),
        )
    };
    let clear = actions("ops");
    assert_eq!(clear["version"], 1);
    assert_eq!(clear["available_actions"], json!([]));
    assert!(set("add", 1).status().is_success());
    let eligible = actions("ops");
    assert_eq!(eligible["version"], 2);
    assert_eq!(eligible["workflow_revision"], graph_revision);
    assert_eq!(eligible["available_actions"], json!(["complete"]));
    assert_eq!(actions("default")["available_actions"], json!([]));
    assert_eq!(
        get("/v1/projects/default/issues/1/labels"),
        json!({"labels":[],"version":1})
    );

    assert!(set("remove", 2).status().is_success());
    assert_eq!(actions("ops")["available_actions"], json!([]));
    assert_eq!(take(&graph_revision, 2).status(), 409);
    assert_eq!(take(&graph_revision, 3).status(), 409);
    assert!(set("add", 3).status().is_success());
    let finished: Value = take(&graph_revision, 4)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(finished["workflow_state"], done.to_string());
    let control = |resource: &str, body: Value| {
        http()
            .put(format!("{url}/v1/projects/ops/{resource}"))
            .bearer_auth(owner)
            .json(&body)
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
    };
    control("pickup", json!({"base_revision":1,"paused":true}));
    control("archive", json!({"base_revision":1,"archived":true}));
    let snapshot = get("/v1/projects/ops/issues/1/labels");
    assert_eq!(snapshot, json!({"version":5,"labels":["manual-check"]}));
    assert_eq!(set("remove", 5).status(), 409);
    assert_eq!(get("/v1/projects/ops/issues/1/labels"), snapshot);
}
