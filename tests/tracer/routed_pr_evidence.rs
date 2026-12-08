use super::deployment::{NamedInstance, success};
use super::quarantine::post;
use super::*;

fn set_route(instance: &NamedInstance, source: &str) {
    let path = format!("{}/v1/policy", instance.url);
    let policy: Value = http()
        .get(&path)
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http()
        .put(path)
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":policy["revision"],"source":source}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
}

#[test]
fn routed_integration_reads_only_current_pr_pins_before_transition() {
    let root = tempfile::tempdir().unwrap();
    let workflow = Uuid::new_v4();
    let review = Uuid::new_v4();
    let done = Uuid::new_v4();
    let definition = json!({
        "id":workflow,"name":"Pull request review","description":null,
        "initial_state_id":review,
        "states":[
            {"id":review,"name":"Check","position":0,"category":"active"},
            {"id":done,"name":"Done","position":1,"category":"terminal"}
        ],
        "transitions":[{
            "id":Uuid::new_v4(),"action":"accept","source_state_id":review,"destination_state_id":done,
            "actors":[{"kind":"external","name":"tracer"}],
            "requirements":[
                {"name":"review-pr","kind":"pull_request","content_type_prefix":null},
                {"name":"private-note","kind":"text","content_type_prefix":null}
            ]
        }]
    });
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let integration = activation::named_actor(&instance, root.path());
    let graph: Value = post(&format!("{url}/v1/workflows"), &instance.owner, definition)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let owner = |path: &str| {
        http()
            .get(format!("{url}{path}"))
            .bearer_auth(instance.owner.as_str())
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    post(
        &format!("{url}/v1/projects"),
        instance.owner.as_str(),
        json!({"id":"ops","name":"Operations","workflow_id":workflow,"workflow_revision":graph["revision"]}),
    ).error_for_status().unwrap();
    let issue: Value = post(
        &format!("{url}/v1/projects/ops/issues"),
        instance.owner.as_str(),
        json!({"title":"Check the PR","request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let issue_id = issue["issue_id"].as_str().unwrap();
    let grant = |scope: Value| {
        let resource = "/v1/integrations/tracer/grant";
        let current = owner(resource);
        http()
            .put(format!("{url}{resource}"))
            .bearer_auth(instance.owner.as_str())
            .json(&json!({"expected":current["version"],"grant":scope}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    };
    grant(json!({"scope":"selected","project_ids":["default","ops"]}));
    let base = "/v1/integration/projects/ops/issues/1";
    let workflow_path = format!("{base}/workflow");
    let inspect = |path: &str, bearer: &str| {
        http()
            .get(format!("{url}{path}"))
            .bearer_auth(bearer)
            .send()
            .unwrap()
    };
    let denied = |path: &str, bearer: &str, status| {
        let response = inspect(path, bearer);
        assert_eq!(response.status().as_u16(), status);
        let text = response.text().unwrap();
        assert!(!text.contains("https://"), "{text}");
        text
    };
    let unauthorized = denied(&workflow_path, integration.as_str(), 403);
    for key in [instance.owner.as_str(), RUNNER, "sk-shr-fixture"] {
        assert_eq!(denied(&workflow_path, key, 403), unauthorized);
    }
    for project in ["default", "foreign"] {
        let path = format!("/v1/integration/projects/{project}/issues/{issue_id}/workflow");
        assert_eq!(denied(&path, integration.as_str(), 403), unauthorized);
    }
    for project in ["Ops", "auto"] {
        denied(
            &format!("/v1/integration/projects/{project}/issues/{issue_id}/workflow"),
            integration.as_str(),
            422,
        );
    }

    let install = |destination: Value| {
        set_route(
            &instance,
            &format!("package shunt.routing\ndestination := {destination}"),
        );
    };
    let view = |path: &str| {
        let mut snapshot = None;
        wait_until(|| {
            let response = inspect(path, integration.as_str());
            if response.status().is_success() {
                assert_eq!(response.headers()["cache-control"], "no-store");
                snapshot = Some(response.json::<Value>().unwrap());
                return true;
            }
            assert_eq!(response.status(), 403);
            false
        });
        snapshot.unwrap()
    };
    install(json!({"kind":"external_actor","actor":"tracer"}));
    let missing = view(&workflow_path);
    assert_eq!(missing["issue_id"], issue_id);
    assert_eq!(missing["artifact_gates"]["accept"][0]["status"], "missing");
    assert!(missing.get("pull_requests").is_none());
    let attach = |version: &Value, name: &str, kind: &str, body: &str| {
        http()
            .post(format!("{url}/v1/projects/ops/issues/1/artifacts"))
            .bearer_auth(instance.owner.as_str())
            .query(&[
                ("name", name.to_string()),
                ("request_id", Uuid::new_v4().to_string()),
                ("base_version", version.to_string()),
                (
                    "sha256",
                    hex::encode(ring::digest::digest(&ring::digest::SHA256, body.as_bytes())),
                ),
                ("kind", kind.to_string()),
            ])
            .body(body.to_string())
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };

    let old = "https://review.example.invalid/team/repository/pull/23";
    let new = "https://review.example.invalid/team/repository/pull/24";
    let other = "https://review.example.invalid/team/repository/pull/999";
    let first = attach(&missing["version"], "review-pr", "pull_request", old);
    let ungated = attach(
        &first["issue_version"],
        "unrelated-pr",
        "pull_request",
        other,
    );
    let note = attach(
        &ungated["issue_version"],
        "private-note",
        "text",
        "private-body",
    );
    let old_view = view(&workflow_path);
    let old_pin = &old_view["artifact_gates"]["accept"][0]["version_id"];
    assert_eq!(old_pin, &first["version_id"]);
    assert_eq!(
        old_view["pull_requests"],
        json!([{"version_id":old_pin,"url":old}])
    );
    assert!(
        !old_view.to_string().contains(other) && !old_view.to_string().contains("private-body")
    );
    assert_eq!(
        old_view["artifact_gates"]["accept"][1]["version_id"],
        note["version_id"]
    );

    let replacement = attach(&old_view["version"], "review-pr", "pull_request", new);
    install(json!({"kind":"any_actor"}));
    let current = view(&workflow_path);
    let current_pin = &current["artifact_gates"]["accept"][0]["version_id"];
    assert_eq!(current_pin, &replacement["version_id"]);
    assert_eq!(
        current["pull_requests"],
        json!([{"version_id":current_pin,"url":new}])
    );
    assert!(!current.to_string().contains(old));
    denied(
        &format!(
            "/v1/projects/ops/issues/1/artifacts/{current_pin_id}",
            current_pin_id = current_pin.as_str().unwrap()
        ),
        integration.as_str(),
        403,
    );
    let legacy = inspect(
        &format!("/v1/issues/{issue_id}/workflow"),
        integration.as_str(),
    );
    assert!(!legacy.status().is_success());
    assert!(!legacy.text().unwrap().contains(new));
    install(json!({"kind":"agent","pairs":[{"model":"local-command","effort":"fixed"}]}));
    assert_eq!(
        denied(&workflow_path, integration.as_str(), 403),
        unauthorized
    );

    install(json!({"kind":"external_actor","actor":"tracer"}));
    let _ = view(&workflow_path);
    grant(json!({"scope":"revoked"}));
    assert_eq!(
        denied(&workflow_path, integration.as_str(), 403),
        unauthorized
    );
    grant(json!({"scope":"selected","project_ids":["ops"]}));
    let eligible = view(&workflow_path);
    let pins = eligible["artifact_gates"]["accept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|gate| gate["version_id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(
        eligible["pull_requests"],
        json!([{"version_id":pins[0],"url":new}])
    );
    let advance = |pins: Vec<Value>| {
        post(
            &format!("{url}/v1/integration/projects/ops/issues/{issue_id}/transition/accept"),
            integration.as_str(),
            json!({"base_version":eligible["version"],"workflow_revision":eligible["workflow_revision"],"evidence_versions":pins}),
        )
    };
    assert_eq!(
        advance(vec![old_pin.clone(), pins[1].clone()]).status(),
        409
    );
    let terminal: Value = advance(pins).error_for_status().unwrap().json().unwrap();
    assert_eq!(terminal["workflow_state"], done.to_string());
    assert_eq!(
        denied(&workflow_path, integration.as_str(), 403),
        unauthorized
    );
}

#[test]
fn routed_pr_from_the_current_entry_survives_ci_attachment_but_not_pr_replacement() {
    use super::declarations::{claim_fixture, connect_work, register};
    use shunt::runner_declaration::Declaration;

    let root = tempfile::tempdir().unwrap();
    let workflow = Uuid::new_v4();
    let implement = Uuid::new_v4();
    let check = Uuid::new_v4();
    let done = Uuid::new_v4();
    let definition = json!({
        "id":workflow,"name":"Check CI","description":null,
        "initial_state_id":implement,"states":[
            {"id":implement,"name":"Implement","position":0,"category":"active"},
            {"id":check,"name":"Check","position":1,"category":"active"},
            {"id":done,"name":"Done","position":2,"category":"terminal"}
        ],"transitions":[
            {"id":Uuid::new_v4(),"action":"submit","source_state_id":implement,"destination_state_id":check,
             "actors":[{"kind":"agent"}],
             "requirements":[{"name":"pr","kind":"pull_request","content_type_prefix":null}]},
            {"id":Uuid::new_v4(),"action":"accept","source_state_id":check,"destination_state_id":done,
             "actors":[{"kind":"external","name":"tracer"}],
             "requirements":[{"name":"ci","kind":"text","content_type_prefix":null}]}
        ]
    });
    let (_server, instance) = NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let integration = activation::named_actor(&instance, root.path());
    let graph: Value = post(&format!("{url}/v1/workflows"), &instance.owner, definition)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let get = |path: &str, key: &str| {
        http()
            .get(format!("{url}{path}"))
            .bearer_auth(key)
            .send()
            .unwrap()
    };
    post(&format!("{url}/v1/projects"),instance.owner.as_str(),
        json!({"id":"ops","name":"Operations","workflow_id":workflow,"workflow_revision":graph["revision"]}))
        .error_for_status().unwrap();
    let grant: Value = get("/v1/integrations/tracer/grant", instance.owner.as_str())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    http().put(format!("{url}/v1/integrations/tracer/grant")).bearer_auth(instance.owner.as_str())
        .json(&json!({"expected":grant["version"],"grant":{"scope":"selected","project_ids":["default","ops"]}}))
        .send().unwrap().error_for_status().unwrap();
    success(instance.cli().args([
        "--project",
        "work/ops",
        "project",
        "set-agent-pairs",
        &implement.to_string(),
        "--base-revision",
        "0",
        "--pair",
        "local-command",
        "fixed",
    ]));
    let origin = &instance.origin;
    register_fixture_runner_as(origin, &instance.owner, RUNNER).unwrap();
    let policy = |target: &str| {
        set_route(
            &instance,
            &format!(
                "package shunt.routing\ndestination := {{\"kind\":\"agent\",\"pairs\":[{{\"model\":\"local-command\",\"effort\":\"fixed\"}}]}} if input.state.id == \"{implement}\"\ndestination := {target} if input.state.id == \"{check}\""
            ),
        );
    };
    let actor = r#"{"kind":"external_actor","actor":"tracer"}"#;
    policy(actor);
    let create = |title: &str| {
        post(
            &format!("{url}/v1/projects/ops/issues"),
            instance.owner.as_str(),
            json!({"title":title,"request_id":Uuid::new_v4()}),
        )
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .unwrap()
    };
    let accepted = create("Read the PR and accept");
    let replaced = create("Replace the pinned PR");
    let declaration = Declaration::local_command().with_enabled_agents(Some(vec![
        format!("work/ops/{workflow}/{implement}").parse().unwrap(),
    ]));
    let mut stream = BufReader::new(
        connect_work(
            origin,
            RUNNER,
            &serde_json::to_value(declaration).unwrap(),
            WAIT,
        )
        .error_for_status()
        .unwrap(),
    );
    let offer = frame(&mut stream);
    let assignment: Value = register(origin, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run = assignment["run_id"].as_str().unwrap();
    let key = assignment["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let issue_path = |issue: &Value| {
        format!(
            "/v1/projects/ops/issues/{}",
            issue["issue_id"].as_str().unwrap()
        )
    };
    let preflight_path = |issue: &Value| {
        format!(
            "/v1/integration/projects/ops/issues/{}/workflow",
            issue["issue_id"].as_str().unwrap()
        )
    };
    let attach = |issue: &Value, version: &Value, name: &str, kind: &str, body: &str| {
        http()
            .post(format!("{url}{}/artifacts", issue_path(issue)))
            .bearer_auth(instance.owner.as_str())
            .query(&[
                ("name", name.to_string()),
                ("request_id", Uuid::new_v4().to_string()),
                ("base_version", version.to_string()),
                ("kind", kind.to_string()),
                (
                    "sha256",
                    hex::encode(ring::digest::digest(&ring::digest::SHA256, body.as_bytes())),
                ),
            ])
            .body(body.to_string())
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let inspect = |issue: &Value| {
        let mut result = None;
        wait_until_named("current Check route", || {
            let response = get(&preflight_path(issue), integration.as_str());
            if response.status().is_success() {
                result = Some(response.json::<Value>().unwrap());
                true
            } else {
                assert_eq!(response.status(), 403);
                false
            }
        });
        result.unwrap()
    };
    let pr = "https://review.example.invalid/team/repository/pull/25";
    let mut pins = Vec::new();
    for task in [&accepted, &replaced] {
        let claim = claim_fixture(origin, run, key, execution);
        let detail: Value = get(&issue_path(task), instance.owner.as_str())
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(detail["claim"]["id"], claim);
        let receipt = attach(task, &detail["version"], "pr", "pull_request", pr);
        let result: Value = post(
            &format!("{origin}/v1/agents/{run}/claims/{claim}/action"),
            key,
            json!({"execution_id":execution,"action":"submit","body":{
                "base_version":receipt["issue_version"],"workflow_revision":graph["revision"],
                "evidence_versions":[receipt["version_id"]]
            }}),
        )
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
        assert_eq!(result["state"], check.to_string());
        let current = inspect(task);
        assert_eq!(
            current["artifact_gates"]["accept"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            current["artifact_gates"]["accept"][0]["requirement"]["name"],
            "ci"
        );
        assert_eq!(
            current["pull_requests"],
            json!([{"version_id":receipt["version_id"],"url":pr}])
        );
        pins.push(current["pull_requests"][0]["version_id"].clone());
    }
    let before = inspect(&replaced);
    let new_pr = "https://review.example.invalid/team/repository/pull/26";
    attach(&replaced, &before["version"], "pr", "pull_request", new_pr);
    let after = inspect(&replaced);
    assert!(after.get("pull_requests").is_none());
    assert!(!after.to_string().contains(pr) && !after.to_string().contains(new_pr));

    let before_ci = inspect(&accepted);
    let ci = attach(
        &accepted,
        &before_ci["version"],
        "ci",
        "text",
        "checks passed",
    );
    let ready = inspect(&accepted);
    assert_eq!(
        ready["pull_requests"],
        json!([{"version_id":pins[0],"url":pr}])
    );
    assert!(!ready.to_string().contains("checks passed"));
    let checks = &ready["artifact_gates"]["accept"][0]["version_id"];
    assert_eq!(checks, &ci["version_id"]);
    let issue_id = accepted["issue_id"].as_str().unwrap();
    let wrong_scope = post(
        &format!("{url}/v1/integration/projects/default/issues/{issue_id}/transition/accept"),
        integration.as_str(),
        json!({"base_version":ready["version"],"workflow_revision":ready["workflow_revision"],"evidence_versions":[checks]}),
    );
    assert_eq!(wrong_scope.status(), 403);
    assert_eq!(inspect(&accepted)["version"], ready["version"]);

    let transition = |reference: &str, base: &Value| {
        command()
            .env("SHUNT_API_KEY", integration.as_str())
            .env("SHUNT_SERVER", origin)
            .args([
                "issue",
                "transition",
                reference,
                "accept",
                "--base-version",
                &base.to_string(),
                "--workflow-revision",
                &ready["workflow_revision"].to_string(),
                "--evidence-version",
                checks.as_str().unwrap(),
            ])
            .output()
            .unwrap()
    };
    let detail: Value = get(&issue_path(&accepted), instance.owner.as_str())
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let reference = format!("work/ops/{}", detail["number"].as_i64().unwrap());
    let stale = transition(&reference, &before_ci["version"]);
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("HTTP 409"));
    assert_eq!(inspect(&accepted)["version"], ready["version"]);
    let completed = transition(&reference, &ready["version"]);
    assert!(completed.status.success(), "{completed:?}");
    let terminal: Value = serde_json::from_slice(&completed.stdout).unwrap();
    assert_eq!(terminal["workflow_state"], done.to_string());
    assert_eq!(
        get(&preflight_path(&accepted), integration.as_str()).status(),
        403
    );
}
