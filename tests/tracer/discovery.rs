use super::*;
use shunt::workflow::{WORKFLOW_REVISION, WorkflowStateId};

fn issue_command(instance: &deployment::NamedInstance, args: &[&str]) -> std::process::Output {
    instance
        .cli()
        .env("SHUNT_PROJECT", "work/default")
        .args(["issue"])
        .args(args)
        .output()
        .unwrap()
}

fn issue_text(instance: &deployment::NamedInstance, args: &[&str]) -> String {
    let output = issue_command(instance, args);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn issue_list_shows_a_single_line_preview_and_keeps_the_json_page() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let task = format!(
        "Read\n\tfirst\r\n\u{1b}[2J\u{8}\u{202e} {}",
        "é".repeat(100)
    );
    let id = blockers::named_new_issue(&instance, &task);

    let display = issue_text(&instance, &["list", "--output", "table"]);
    let prefix = "Read first \u{1b}[2J\u{8}\u{202e} ";
    let suffix = "é".repeat(80 - prefix.chars().count());
    let page = instance.issue(&["list"]);
    let item = &page["items"][0];
    let state = item["workflow_state_name"].as_str().unwrap();
    let state_id = item["workflow_state"].as_str().unwrap();
    let category = item["workflow_state_kind"].as_str().unwrap();
    let status = item["effective_status"].as_str().unwrap();
    let expected_title = format!("\"Read first \\u{{1b}}[2J\\u{{8}}\\u{{202e}} {suffix}\"…");
    let lines: Vec<_> = display.lines().collect();
    assert_eq!(lines.len(), 2, "{display}");
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["REFERENCE", "STATE", "CATEGORY", "STATUS", "TITLE"]
    );
    let metadata = lines[1].strip_suffix(&expected_title).unwrap();
    assert_eq!(
        metadata.split_whitespace().collect::<Vec<_>>(),
        ["work/default/1", state, category, status]
    );
    assert!(!display.contains(state_id), "{display}");
    let verbose = issue_text(&instance, &["list", "--output", "table", "--verbose"]);
    for value in [
        state_id,
        item["workflow_name"].as_str().unwrap(),
        item["workflow_id"].as_str().unwrap(),
    ] {
        assert!(verbose.contains(value), "{value}: {verbose}");
    }
    let selected = instance
        .cli()
        .args(["--project", "work/default", "issue", "list", "--json"])
        .output()
        .unwrap();
    assert!(selected.status.success(), "{selected:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&selected.stdout).unwrap(),
        page
    );
    let response: Value = http()
        .get(format!("{url}/v1/projects/default/issues"))
        .bearer_auth(&instance.owner)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(page, response);
    assert_eq!(page["items"][0]["issue_id"], id);
    assert_eq!(page["items"][0]["title"], task);
    let shown = instance.issue(&["show", "1"]);
    for field in [
        "workflow_id",
        "workflow_name",
        "workflow_state",
        "workflow_state_name",
        "workflow_state_kind",
        "effective_status",
    ] {
        let listed = &page["items"][0][field];
        assert!(!listed.is_null(), "{field} missing from the list");
        assert_eq!(&shown[field], listed, "{field}");
    }
    assert_eq!(shown["workflow_state_kind"], "active");
    assert_eq!(
        shown["workflow_state_category"],
        shown["workflow_state_kind"]
    );
    let detail = issue_text(&instance, &["show", "1", "--output", "table"]);
    assert!(detail.contains(&id) && detail.contains("Read\\n") && !detail.contains('\u{1b}'));
    for value in [state, state_id, category, status] {
        assert!(detail.contains(value), "{value}: {detail}");
    }
    let wrong = issue_command(&instance, &["list", "--verbose"]);
    assert!(!wrong.status.success());
    assert!(wrong.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("--verbose requires --output table"));
    let help = issue_text(&instance, &["list", "--help"]);
    assert!(help.contains("--output") && help.contains("JSON Output (default)"));
    assert!(help.contains("--cursor") && help.contains("using the same filters"));
    let wrong = instance
        .cli()
        .args(["--project", "work/other", "issue", "list"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(wrong.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("HTTP 404"));
}

#[test]
fn run_issue_references_use_the_admitted_project_without_extending_access() {
    use super::declarations::{connect_work, register};
    use shunt::runner_declaration::Declaration;

    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let origin = &instance.origin;
    let url = &instance.url;
    let actor = activation::named_actor(&instance, root.path());
    let project_name = "Ops / Láminas + Night & Day";
    let default = instance.issue(&["create", "--title", "default issue"]);
    let default = default["issue_id"].as_str().unwrap();
    let owner = instance
        .cli()
        .args(["--project", "work/default", "project", "show"])
        .output()
        .unwrap();
    assert!(owner.status.success(), "{owner:?}");
    let project: Value = serde_json::from_slice(&owner.stdout).unwrap();
    let workflow = project["default_workflow_id"].as_str().unwrap();
    let state = WorkflowStateId::IMPLEMENT.as_str();
    let project_path = format!("{url}/v1/projects");
    let create_project = |id, name| {
        http()
            .post(&project_path)
            .bearer_auth(instance.owner.as_str())
            .json(&json!({"id":id,"name":name,"workflow_id":workflow,
                "workflow_revision":WORKFLOW_REVISION}))
            .send()
            .unwrap()
    };
    assert!(create_project("ops", project_name).status().is_success());
    assert_eq!(create_project("auto", "Reserved ID").status(), 422);
    let label: Value = create_project("label-only", "auto")
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(label["name"], "auto");
    // A display name cannot shadow an existing canonical ID.
    assert_eq!(create_project("other", "ops").status(), 409);
    let first = deployment::success(instance.cli().args([
        "--project",
        "work/ops",
        "issue",
        "create",
        "--title",
        "first ops issue",
    ]));
    let second = deployment::success(instance.cli().args([
        "--project",
        "work/ops",
        "issue",
        "create",
        "--title",
        "unclaimed ops issue",
    ]));
    let first = first["issue_id"].as_str().unwrap();
    let second = second["issue_id"].as_str().unwrap();
    instance.configure_fixed_runner();
    let declaration =
        serde_json::to_value(Declaration::local_command().with_enabled_agents(Some(vec![
            format!("work/ops/{workflow}/{state}").parse().unwrap(),
        ])))
        .unwrap();
    let mut work = BufReader::new(
        connect_work(origin, RUNNER, &declaration, WAIT)
            .error_for_status()
            .unwrap(),
    );
    let offer = frame(&mut work);
    assert_eq!(offer["project_id"], "ops");
    let run: Value = register(origin, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let id = run["run_id"].as_str().unwrap();
    let key = run["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4().to_string();
    let web = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let detail = |project: &str, reference: &str, bearer: &str, actor: Option<(&str, &str)>| {
        let mut endpoint = reqwest::Url::parse(url).unwrap();
        endpoint
            .path_segments_mut()
            .unwrap()
            .extend(["v1", "projects", project, "issues", reference]);
        let request = web.get(endpoint).bearer_auth(bearer);
        let request = match actor {
            Some((run, execution)) => {
                request.query(&[("run_id", run), ("execution_id", execution)])
            }
            None => request,
        };
        request.send().unwrap()
    };
    let admitted = Some((id, execution.as_str()));
    assert_eq!(detail("auto", "1", key, admitted).status(), 403);
    let lookup = |reference: &str, key: &str, execution: &str| {
        http()
            .get(format!("{url}/v1/agents/{id}/issues/resolve"))
            .bearer_auth(key)
            .query(&[("execution_id", execution), ("reference", reference)])
            .send()
            .unwrap()
    };
    assert_eq!(lookup("1", key, &execution).status(), 403);
    quarantine::post(
        &format!("{origin}/v1/runs/{id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let execution_id = execution.parse().unwrap();
    for reference in ["1", "ops/1", first] {
        let found = lookup(reference, key, &execution)
            .error_for_status()
            .unwrap();
        assert_eq!(found.json::<String>().unwrap(), first);
        for unauthorized in [instance.owner.as_str(), RUNNER, actor.as_str()] {
            assert_eq!(lookup(reference, unauthorized, &execution).status(), 403);
        }
        assert_eq!(
            lookup(reference, key, &Uuid::new_v4().to_string()).status(),
            403
        );
    }
    assert_eq!(lookup("Ops/1", key, &execution).status(), 422);
    assert_eq!(
        lookup(&format!("{project_name}/1"), key, &execution).status(),
        422
    );
    let mut missing_body = None;
    for reference in ["default/1", default, "ops/9999", "missing/1"] {
        let denied = lookup(reference, key, &execution);
        assert_eq!(denied.status(), 404);
        let body = denied.text().unwrap();
        assert_eq!(missing_body.get_or_insert(body.clone()), &body);
    }

    let run_cmd = |args: &[&str]| {
        command()
            .env("SHUNT_API_KEY", key)
            .env("SHUNT_SERVER", origin)
            .env("SHUNT_PROJECT", "work/default")
            .env("SHUNT_AGENT_RUN", id)
            .env("SHUNT_AGENT_EXECUTION", &execution)
            .args(args)
            .output()
            .unwrap()
    };
    let value = |args: &[&str]| -> Value {
        let output = run_cmd(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let show = value(&["issue", "show", first]);
    for reference in ["1", first] {
        let agent: Value = detail("auto", reference, key, admitted)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(agent, show);
        assert!(agent.get("previous_attempts").is_none());
        let explicit: Value = detail("ops", reference, key, admitted)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(explicit, show);
        assert_eq!(detail("default", reference, key, admitted).status(), 404);
        let owner: Value = detail("ops", reference, instance.owner.as_str(), None)
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        assert_eq!(owner["issue_id"], first);
        assert_eq!(owner["title"], "first ops issue");
        assert!(owner["previous_attempts"].is_array());
    }
    assert_eq!(
        detail(project_name, "1", instance.owner.as_str(), None).status(),
        404
    );
    assert_eq!(
        detail("auto", "1", instance.owner.as_str(), None).status(),
        403
    );
    assert_eq!(detail("auto", "1", key, None).status(), 403);
    for unauthorized in [
        instance.owner.as_str(),
        RUNNER,
        actor.as_str(),
        "sk-shr-dummy",
    ] {
        assert_eq!(detail("auto", "1", unauthorized, admitted).status(), 403);
    }
    for (bad_run, bad_execution) in [
        (Uuid::new_v4().to_string(), execution.clone()),
        (id.to_owned(), Uuid::new_v4().to_string()),
    ] {
        assert_eq!(
            detail("auto", "1", key, Some((&bad_run, &bad_execution))).status(),
            403
        );
    }
    assert_eq!(
        detail("default", first, instance.owner.as_str(), None).status(),
        404
    );
    assert_eq!(
        detail("ops", "9999", instance.owner.as_str(), None).status(),
        404
    );
    assert_eq!(detail("auto", default, key, admitted).status(), 404);
    assert_eq!(detail("auto", "9999", key, admitted).status(), 404);
    assert_eq!(detail("ops", "1", key, None).status(), 403);
    assert_eq!(
        detail("ops", "1", instance.owner.as_str(), admitted).status(),
        403
    );
    assert_eq!(detail("default", "1", key, admitted).status(), 404);
    for invalid in ["0", "-1", "9223372036854775808", "work/ops/1"] {
        assert_eq!(
            detail("ops", invalid, instance.owner.as_str(), None).status(),
            422
        );
        assert_eq!(detail("auto", invalid, key, admitted).status(), 422);
    }

    assert_eq!(show["issue_id"], first);
    assert_eq!(value(&["--project", "ops", "issue", "show", first]), show);
    let wrong_project_uuid = run_cmd(&["--project", "default", "issue", "show", first]);
    assert!(!wrong_project_uuid.status.success() && wrong_project_uuid.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong_project_uuid.stderr).contains("HTTP 404"));
    for reference in ["1", "work/ops/1"] {
        assert_eq!(value(&["issue", "show", reference]), show);
    }
    for reference in ["work/default/1", default, "work/ops/9999", "missing/ops/1"] {
        let denied = run_cmd(&["issue", "show", reference]);
        assert!(!denied.status.success() && denied.stdout.is_empty());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("HTTP 404"));
    }
    assert_eq!(
        run_cmd(&["issue", "show", &format!("{project_name}/1")])
            .status
            .code(),
        Some(2)
    );
    declarations::claim_fixture(origin, id, key, execution_id);
    let actions = value(&["issue", "actions", "work/ops/1"]);
    assert_eq!(actions["issue_id"], first);
    let claimed_note = value(&["issue", "comment", "work/ops/1", "--body", "claimed note"]);
    let claimed_page = value(&["issue", "comments", "1"]);
    assert_eq!(claimed_page["items"][0]["body"], "claimed note");
    assert_eq!(
        claimed_page["items"][0]["issue_version"],
        claimed_note["issue_version"]
    );
    let denied_comment = run_cmd(&["issue", "comment", "work/default/1", "--body", "denied"]);
    assert!(!denied_comment.status.success() && denied_comment.stdout.is_empty());
    assert!(String::from_utf8_lossy(&denied_comment.stderr).contains("HTTP 404"));
    let note = value(&["issue", "comment", "work/ops/2", "--body", "numbered note"]);
    let note_version = note["issue_version"].as_i64().unwrap();
    let page = value(&["issue", "comments", "2"]);
    assert_eq!(page["items"][0]["body"], "numbered note");
    assert_eq!(page["items"][0]["issue_version"], note_version);

    for (verb, blocker, blocked) in [("block", "1", "work/ops/2"), ("unblock", "work/ops/1", "2")] {
        let output = run_cmd(&["issue", verb, blocker, blocked]);
        assert!(output.status.success(), "{verb}: {output:?}");
    }

    let attach = |reference: &str, version: &str, request: &str| {
        run_cmd(&[
            "artifact",
            "attach",
            reference,
            "evidence",
            "--link",
            "https://example.invalid/proof",
            "--base-version",
            version,
            "--request-id",
            request,
        ])
    };
    let request = Uuid::new_v4().to_string();
    let denied = attach("2", &note_version.to_string(), &request);
    assert!(!denied.status.success() && denied.stdout.is_empty());
    // Resolve an unclaimed issue for reading, but never for publishing evidence.
    assert_eq!(value(&["issue", "show", "2"])["issue_id"], second);
    let base_view = value(&["issue", "show", "1"]);
    let base = base_view["version"].to_string();
    let cross_project = attach("work/default/1", &base, &request);
    assert!(!cross_project.status.success() && cross_project.stdout.is_empty());
    assert!(String::from_utf8_lossy(&cross_project.stderr).contains("HTTP 404"));
    let payload = b"https://example.invalid/proof";
    let hash = hex::encode(ring::digest::digest(&ring::digest::SHA256, payload));
    let raw_upload = |path: &str, credential: &str| {
        http()
            .post(format!("{url}{path}"))
            .bearer_auth(credential)
            .query(&[
                ("name", "evidence"),
                ("base_version", base.as_str()),
                ("request_id", request.as_str()),
                ("sha256", hash.as_str()),
                ("kind", "link"),
                ("project", "ops"),
            ])
            .body(payload.as_slice())
            .send()
            .unwrap()
    };
    assert_eq!(
        raw_upload(
            &format!("/v1/agents/{id}/executions/{execution}/issues/invalid/artifacts"),
            key,
        )
        .status(),
        400
    );
    assert_eq!(
        raw_upload(
            &format!("/v1/issues/{first}/artifacts"),
            instance.owner.as_str()
        )
        .status(),
        422
    );
    assert_eq!(value(&["issue", "show", "1"]), base_view);
    let written = attach("work/ops/1", &base, &request);
    assert!(written.status.success(), "{written:?}");
    let retry = attach(first, &base, &request);
    assert!(retry.status.success(), "{retry:?}");
    let receipt: Value = serde_json::from_slice(&written.stdout).unwrap();
    assert_eq!(receipt["version"], 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&retry.stdout).unwrap(),
        receipt
    );
    let version = receipt["issue_version"].to_string();
    let revision = actions["workflow_revision"].to_string();
    value(&[
        "issue",
        "transition",
        "1",
        "complete",
        "--base-version",
        &version,
        "--workflow-revision",
        &revision,
    ]);
    assert_eq!(
        value(&["issue", "show", first])["workflow_state"],
        WorkflowStateId::DONE.as_str()
    );
    quarantine::post(
        &format!("{origin}/v1/runs/{id}/finish"),
        key,
        json!({"execution_id":execution,"report":{"process":{"status":"exited","code":0,"checkouts":[]}}}),
    ).error_for_status().unwrap();
    for reference in ["1", first] {
        assert_eq!(detail("auto", reference, key, admitted).status(), 403);
    }
}
