use super::activity::{QUEUE_BUILD, QUEUE_INITIAL, queue_definition};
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
fn issue_numbers_use_the_selected_project_and_preserve_uuid_parsing() {
    let left_root = tempfile::tempdir().unwrap();
    let right_root = tempfile::tempdir().unwrap();
    let (_left, left) = deployment::NamedInstance::start(left_root.path(), "work");
    let (_right, right) = deployment::NamedInstance::start(right_root.path(), "work");
    let left_id = blockers::named_new_issue(&left, "first in left project");
    let right_id = blockers::named_new_issue(&right, "first in right project");
    let left_second = blockers::named_new_issue(&left, "only in left project");
    assert_ne!(left_id, right_id);

    for (instance, id) in [(&left, &left_id), (&right, &right_id)] {
        let expected = instance.issue(&["show", id]);
        assert_eq!(expected["number"], 1);
        let output = issue_command(instance, &["show", "1"]);
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
        assert_eq!(instance.issue(&["show", "work/default/1"]), expected);
        let simple = id.replace('-', "");
        assert_eq!(instance.issue(&["show", &simple]), expected);
    }
    assert_eq!(left.issue(&["show", "2"])["issue_id"], left_second);
    let missing = issue_command(&right, &["show", "2"]);
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("HTTP 404"));

    // This valid simple UUID also parses as decimal 1. Keep its UUID meaning.
    let numeric_uuid = "00000000000000000000000000000001";
    let missing = issue_command(&left, &["show", numeric_uuid]);
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("HTTP 404"));

    let wrong_project = issue_command(&left, &["show", "work/other/1"]);
    assert!(!wrong_project.status.success() && wrong_project.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong_project.stderr).contains("HTTP 404"));

    for value in [
        "0",
        "9223372036854775808",
        "1%2f2",
        "/1",
        "work/default/",
        "work/default/0",
        "work/default/9223372036854775808",
        "work/default/+1",
    ] {
        let invalid = issue_command(&left, &["show", value]);
        assert_eq!(invalid.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&invalid.stderr).contains("expected a positive issue number")
        );
    }
    let help = issue_command(&left, &["show", "--help"]);
    assert!(help.status.success());
    assert!(
        String::from_utf8_lossy(&help.stdout)
            .contains("Issue UUID, instance/project/number, or number in the selected project")
    );
}

#[test]
fn issue_link_commands_resolve_number_operands_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let prerequisite = blockers::named_new_issue(&instance, "prerequisite");
    let dependent = blockers::named_new_issue(&instance, "dependent");
    let missing = issue_command(
        &instance,
        &[
            "create",
            "--title",
            "do not create",
            "--blocked-by",
            "1",
            "--blocks",
            "99",
        ],
    );
    assert!(!missing.status.success() && missing.stdout.is_empty());
    let error = String::from_utf8_lossy(&missing.stderr);
    assert!(error.contains("HTTP 404"), "{error}");
    assert_eq!(
        instance.issue(&["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let created = issue_command(
        &instance,
        &[
            "create",
            "--title",
            "linked issue",
            "--blocked-by",
            "work/default/1",
            "--blocks",
            &dependent,
        ],
    );
    assert!(created.status.success(), "{:?}", created);
    assert!(created.stderr.is_empty());
    let body: Value = serde_json::from_slice(&created.stdout).unwrap();
    let linked = body["issue_id"].as_str().unwrap();
    assert_eq!(
        instance.issue(&["show", "3"])["blockers"][0]["issue_id"],
        prerequisite
    );
    assert_eq!(
        instance.issue(&["show", "2"])["blockers"][0]["issue_id"],
        linked
    );

    for verb in ["block", "unblock"] {
        let help = issue_command(&instance, &[verb, "--help"]);
        assert!(help.status.success());
        let help = String::from_utf8_lossy(&help.stdout);
        assert!(help.contains(&format!("shunt issue {verb} [OPTIONS] <BLOCKER> <BLOCKED>")));
        assert!(help.contains("--instance <INSTANCE>"));
        assert!(help.contains("Prerequisite issue") && help.contains("Dependent issue"));
    }
    let removed = issue_command(&instance, &["unblock", "1", "3"]);
    assert!(
        removed.status.success() && removed.stdout.is_empty(),
        "{:?}",
        removed
    );
    assert!(removed.stderr.is_empty());
    assert_eq!(instance.issue(&["show", "3"])["blockers"], json!([]));

    let added = issue_command(&instance, &["block", "1", linked]);
    assert!(
        added.status.success() && added.stdout.is_empty(),
        "{added:?}"
    );
    let blocked = instance.issue(&["show", "3"]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["blockers"][0]["issue_id"], prerequisite);
    assert_eq!(instance.issue(&["show", "1"])["blockers"], json!([]));
    let retried = issue_command(&instance, &["block", &prerequisite, "3"]);
    assert!(
        retried.status.success() && retried.stdout.is_empty(),
        "{retried:?}"
    );
    assert_eq!(instance.issue(&["show", "3"]), blocked);
    let removed = issue_command(&instance, &["unblock", &prerequisite, linked]);
    assert!(
        removed.status.success() && removed.stdout.is_empty(),
        "{removed:?}"
    );
    assert_eq!(instance.issue(&["show", "3"])["blockers"], json!([]));

    let alias = issue_command(&instance, &["duplicate", "add", "3", "1"]);
    assert!(
        alias.status.success() && alias.stdout.is_empty(),
        "{:?}",
        alias
    );
    assert!(alias.stderr.is_empty());
    assert_eq!(instance.issue(&["show", "3"])["duplicate_of"], prerequisite);

    for reference in ["3", "work/default/3"] {
        let run_scoped = command()
            .env("SHUNT_API_KEY", "sk-shr-synthetic-run-credential")
            .env("SHUNT_SERVER", &instance.origin)
            .env("SHUNT_AGENT_RUN", Uuid::new_v4().to_string())
            .env("SHUNT_AGENT_EXECUTION", Uuid::new_v4().to_string())
            .args(["issue", "block", &prerequisite, reference])
            .output()
            .unwrap();
        assert!(!run_scoped.status.success() && run_scoped.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&run_scoped.stderr)
                .contains("Shunt request rejected (HTTP 404)")
        );
    }
}

#[test]
fn owner_commands_resolve_issue_arguments_without_changing_results() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let id = blockers::named_new_issue(&instance, "edit by number");
    let original = instance.issue(&["show", &id]);
    for reference in ["work/other/1", "work/default/0"] {
        let rejected = issue_command(
            &instance,
            &[
                "edit",
                reference,
                "--task",
                "do not change",
                "--base-version",
                "1",
            ],
        );
        assert!(!rejected.status.success() && rejected.stdout.is_empty());
        assert_eq!(instance.issue(&["show", &id]), original);
    }
    let agent = command()
        .env("SHUNT_API_KEY", "sk-shr-synthetic-run-credential")
        .env("SHUNT_SERVER", &instance.origin)
        .args(["issue", "show", "work/default/1"])
        .output()
        .unwrap();
    assert!(!agent.status.success() && agent.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&agent.stderr)
            .contains("configure SHUNT_AGENT_RUN as UTF-8 in the environment")
    );

    let changed = issue_command(
        &instance,
        &[
            "edit",
            "work/default/1",
            "--task",
            "updated",
            "--base-version",
            "1",
        ],
    );
    assert!(changed.status.success() && changed.stdout.is_empty() && changed.stderr.is_empty());
    assert_eq!(instance.issue(&["show", &id])["title"], "updated");
    instance.issue(&["comment", "1", "--body", "owner note", "--blind"]);
    assert_eq!(
        instance.issue(&["comments", "1"]),
        instance.issue(&["comments", &id])
    );

    let proof = root.path().join("proof");
    fs::write(&proof, "local evidence").unwrap();
    let artifact = |args: &[&str]| {
        let output = instance
            .cli()
            .env("SHUNT_PROJECT", "work/default")
            .args(["artifact"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let receipt = artifact(&[
        "attach",
        "1",
        "proof",
        "--file",
        proof.to_str().unwrap(),
        "--base-version",
        "3",
    ]);
    assert_eq!(
        artifact(&["current", "work/default/1", "proof"]),
        json!({"version_id":receipt["version_id"],"version":receipt["version"],"issue_version":receipt["issue_version"],
            "kind":"file","content_type":null})
    );
}

#[test]
fn owner_manages_two_projects_through_backup_and_held_restore() {
    let temp = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(temp.path(), "work");
    let url = &instance.url;
    let actor_key = activation::named_actor(&instance, temp.path());
    let starter = instance.default_scope().workflow;
    let graph = instance.install_default_workflow(queue_definition());
    let workflow = graph["id"].as_str().unwrap();
    let revision = graph["revision"].to_string();
    select_fixture_workflow_as(url, &instance.owner, "default", &starter);
    let name = "Ops / Night Shift";
    let reference = "work/ops-7/1";
    let command_in = |instance: &deployment::NamedInstance, ambient: &str, args: &[&str]| {
        let mut cmd = if args.starts_with(&["project", "list"]) || args.starts_with(&["restore"]) {
            instance.instance_cli()
        } else {
            instance.cli()
        };
        cmd.env("SHUNT_PROJECT", ambient)
            .args(args)
            .output()
            .unwrap()
    };
    let command_at = |instance: &deployment::NamedInstance, args: &[&str]| {
        command_in(instance, "work/default", args)
    };
    let read = |instance: &deployment::NamedInstance, args: &[&str]| -> Value {
        let output = command_at(instance, args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let request = Uuid::new_v4().to_string();
    let create = |instance: &deployment::NamedInstance, project: &str, task: &str| {
        read(
            instance,
            &[
                "--project",
                project,
                "issue",
                "create",
                "--title",
                task,
                "--request-id",
                &request,
            ],
        )
    };
    let project_body = json!({"id":"ops-7","name":name,
        "workflow_id":workflow,"workflow_revision":graph["revision"]});
    let sibling_route = "/v1/projects/ops-7/issues";
    let call = |method: reqwest::Method, path: &str, key: &str, body: Option<&Value>| {
        let req = http()
            .request(method, format!("{url}{path}"))
            .bearer_auth(key);
        match body {
            Some(body) => req.json(body).send().unwrap(),
            None => req.send().unwrap(),
        }
    };
    use reqwest::Method;

    assert_eq!(
        read(&instance, &["project", "list"])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for key in [RUNNER, actor_key.as_str()] {
        assert_eq!(
            call(Method::POST, "/v1/projects", key, Some(&project_body)).status(),
            403
        );
    }
    assert_eq!(
        read(
            &instance,
            &[
                "project",
                "create",
                "work/ops-7",
                "--name",
                name,
                "--workflow-id",
                workflow,
                "--workflow-revision",
                &revision
            ]
        )["name"],
        name
    );
    assert_eq!(
        read(&instance, &["project", "list", "--after", "default"])["items"],
        json!([{"id":"ops-7","name":name,"default_workflow_id":workflow}])
    );

    let root = create(&instance, "work/default", "default actor");
    let sibling = create(&instance, "work/ops-7", "sibling agent");
    let root_id = root["issue_id"].as_str().unwrap();
    let sibling_id = sibling["issue_id"].as_str().unwrap();
    assert_ne!(root_id, sibling_id);
    assert_eq!(create(&instance, "work/ops-7", "sibling agent"), sibling);
    assert_eq!(create(&instance, "work/default", "default actor"), root);
    assert_eq!(
        instance.issue(&["show", "work/default/1"])["issue_id"],
        root_id
    );
    let default_initial = instance.issue(&["show", "work/default/1"]);
    let before = instance.issue(&["show", reference]);
    assert_eq!(before["number"], 1);
    assert_eq!(before["issue_id"], sibling_id);
    assert_eq!(before["workflow_state"], QUEUE_INITIAL);
    assert_eq!(before["hold_reason"], "runner_unavailable");
    assert!(before["claim"].is_null());

    for (ambient, selector, expected_ref, expected_issue, ambient_issue) in [
        (
            "work/ops-7",
            "work/default",
            "work/default/1",
            root_id,
            sibling_id,
        ),
        ("work/default", "work/ops-7", reference, sibling_id, root_id),
    ] {
        let output = command_in(
            &instance,
            ambient,
            &["--project", selector, "issue", "list"],
        );
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{output:?}"
        );
        let text = String::from_utf8(output.stdout).unwrap();
        let mut lines = text.lines();
        assert_eq!(
            lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
            ["REFERENCE", "STATE", "TITLE"]
        );
        let printed = lines
            .next()
            .unwrap()
            .trim_start()
            .split_once("  ")
            .unwrap()
            .0;
        assert_eq!(printed, expected_ref);
        let show = |reference: &str| {
            let output = command_in(&instance, ambient, &["issue", "show", "--", reference]);
            assert!(output.status.success(), "{output:?}");
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        assert_eq!(show("1")["issue_id"], ambient_issue);
        assert_eq!(show(printed)["issue_id"], expected_issue);
    }
    assert_eq!(
        instance.issue(&["show", "work/default/1"])["issue_id"],
        root_id
    );
    assert_eq!(
        read(
            &instance,
            &["--project", "work/ops-7", "issue", "list", "--json"]
        ),
        call(Method::GET, sibling_route, instance.owner.as_str(), None)
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .unwrap()
    );
    let configured = command_at(&instance, &["--project", "work/default", "issue", "list"]);
    assert!(configured.status.success());
    assert_eq!(String::from_utf8(configured.stdout).unwrap(), {
        let by_environment = command_at(&instance, &["issue", "list"]);
        assert!(by_environment.status.success());
        String::from_utf8(by_environment.stdout).unwrap()
    });

    for selector in ["work/unknown", "work/ops / Night Shift"] {
        let missing = command_at(
            &instance,
            &["--project", selector, "issue", "list", "--json"],
        );
        assert!(!missing.status.success() && missing.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&missing.stderr).contains(if selector == "work/unknown" {
                "HTTP 404"
            } else {
                "invalid project ID"
            })
        );
    }
    assert_eq!(
        call(
            Method::GET,
            &format!("/v1/issues/{sibling_id}"),
            instance.owner.as_str(),
            None
        )
        .status(),
        404
    );
    assert_eq!(
        call(
            Method::GET,
            &format!("{sibling_route}/{root_id}"),
            instance.owner.as_str(),
            None
        )
        .status(),
        404
    );
    let sibling_path = format!("{sibling_route}/{sibling_id}");
    let patch = json!({"base_version":before["version"],"task":"sibling agent edited"});
    let wrong_path = format!("/v1/projects/default/issues/{sibling_id}");
    assert_eq!(
        call(Method::GET, &wrong_path, instance.owner.as_str(), None).status(),
        404
    );
    assert_eq!(
        call(
            Method::PATCH,
            &wrong_path,
            instance.owner.as_str(),
            Some(&patch)
        )
        .status(),
        404
    );
    assert_eq!(
        call(
            Method::GET,
            "/v1/projects/unknown/issues",
            instance.owner.as_str(),
            None
        )
        .status(),
        404
    );
    assert_eq!(
        call(
            Method::POST,
            "/v1/projects/default/issues",
            instance.owner.as_str(),
            Some(&json!({
                "title":"sibling agent","request_id":request
            }))
        )
        .status(),
        409
    );
    for key in [RUNNER, actor_key.as_str()] {
        assert_eq!(call(Method::GET, "/v1/projects", key, None).status(), 403);
        assert_eq!(call(Method::GET, sibling_route, key, None).status(), 403);
        assert_eq!(call(Method::GET, &sibling_path, key, None).status(), 403);
        assert_eq!(
            call(Method::PATCH, &sibling_path, key, Some(&patch)).status(),
            403
        );
        assert_eq!(
            call(
                Method::POST,
                sibling_route,
                key,
                Some(&json!({"title":"denied","request_id":Uuid::new_v4()}))
            )
            .status(),
            403
        );
    }
    let version = before["version"].to_string();
    let edit = [
        "issue",
        "edit",
        reference,
        "--task",
        "sibling agent edited",
        "--base-version",
        &version,
    ];
    assert!(command_at(&instance, &edit).status.success());
    let stale = call(
        Method::PATCH,
        &sibling_path,
        instance.owner.as_str(),
        Some(&patch),
    );
    assert_eq!(stale.status(), 409);
    assert!(
        stale
            .text()
            .unwrap()
            .contains(&format!("GET {sibling_path}"))
    );
    assert_eq!(
        instance.issue(&["show", reference])["title"],
        "sibling agent edited"
    );
    assert_eq!(instance.issue(&["show", "work/default/1"]), default_initial);

    register_fixture_runner_as(&instance.origin, &instance.owner, RUNNER).unwrap();
    blockers::named_routing(&instance, 1, &["default actor", "sibling actor"]);
    blockers::assert_no_offer(instance.availability(RUNNER, Duration::from_millis(250)));
    let create_sibling = |task: &str, flags: &[&str]| {
        command_at(
            &instance,
            &[
                &[
                    "--project",
                    "work/ops-7",
                    "issue",
                    "create",
                    "--title",
                    task,
                ][..],
                flags,
            ]
            .concat(),
        )
    };
    let actor_sibling = create_sibling("sibling dependent", &[]);
    assert!(actor_sibling.status.success(), "{actor_sibling:?}");
    let other: Value = serde_json::from_slice(&actor_sibling.stdout).unwrap();
    let other_id = other["issue_id"].as_str().unwrap();
    let linked = create_sibling(
        "related",
        &["--blocked-by", "1", "--blocks", "work/ops-7/2"],
    );
    assert!(linked.status.success(), "{linked:?}");
    let linked: Value = serde_json::from_slice(&linked.stdout).unwrap();
    assert_eq!(
        instance.issue(&["show", "work/ops-7/3"])["blockers"][0]["issue_id"],
        sibling_id
    );
    assert_eq!(
        instance.issue(&["show", "work/ops-7/2"])["blockers"][0]["issue_id"],
        linked["issue_id"]
    );
    let duplicate = create_sibling("duplicate", &["--duplicate-of", reference]);
    assert!(duplicate.status.success(), "{duplicate:?}");
    assert_eq!(
        instance.issue(&["show", "work/ops-7/4"])["duplicate_of"],
        sibling_id
    );
    let default_before = instance.issue(&["show", "work/default/1"]);
    for (flag, target) in [
        ("--blocked-by", "work/default/1"),
        ("--blocks", "work/default/1"),
        ("--duplicate-of", "work/default/1"),
        ("--blocked-by", root_id),
    ] {
        let result = create_sibling("must not create", &[flag, target]);
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{result:?}"
        );
    }
    assert_eq!(instance.issue(&["show", "work/default/1"]), default_before);
    let list = |instance: &deployment::NamedInstance, project: &str| {
        read(instance, &["--project", project, "issue", "list", "--json"])
    };
    assert_eq!(
        list(&instance, "work/ops-7")["items"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let page = read(
        &instance,
        &[
            "--project",
            "work/ops-7",
            "issue",
            "list",
            "--limit",
            "1",
            "--json",
        ],
    );
    let cursor = page["next_cursor"].as_str().unwrap();
    assert_eq!(
        call(
            Method::GET,
            &format!("/v1/projects/default/issues?limit=1&cursor={cursor}"),
            instance.owner.as_str(),
            None
        )
        .status(),
        422
    );
    assert_eq!(
        read(
            &instance,
            &[
                "--project",
                "work/ops-7",
                "issue",
                "list",
                "--limit",
                "1",
                "--cursor",
                cursor,
                "--json"
            ]
        )["items"][0]["issue_id"],
        other_id
    );

    let actor = create_sibling("sibling actor", &[]);
    assert!(actor.status.success(), "{actor:?}");
    let actor: Value = serde_json::from_slice(&actor.stdout).unwrap();
    let actor_id = actor["issue_id"].as_str().unwrap();
    let actor_issue = instance.issue(&["show", "work/ops-7/5"]);
    assert_eq!(actor_issue["workflow_state"], QUEUE_INITIAL);
    assert_eq!(actor_issue["hold_reason"], "runner_unavailable");

    let actor_snapshot = |url: &str, key: &str| {
        let mut stream = activity::stream_as(&format!("{url}/v1/activity?snapshot=true"), key);
        let packet = frame(&mut stream);
        assert_eq!(packet["type"], "snapshot");
        packet["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["issue_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    let check_actor = |url: &str, key: &str| {
        wait_until(|| actor_snapshot(url, key) == [root_id]);
        assert_eq!(
            http()
                .get(format!("{url}/v1/issues/{actor_id}/workflow"))
                .bearer_auth(key)
                .send()
                .unwrap()
                .status(),
            404
        );
    };
    check_actor(url, actor_key.as_str());
    http()
        .put(format!(
            "{url}/v1/projects/default/states/{QUEUE_INITIAL}/agent-pairs"
        ))
        .bearer_auth(&instance.owner)
        .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    select_fixture_workflow_as(url, &instance.owner, "default", workflow);
    let own_agent = instance.issue(&["create", "--title", "default agent"]);
    activity::stop_activity_server(server);
    let snapshot = named_backup::Snapshot::new(temp.path(), &instance).unwrap();
    let restored_path = temp.path().join("restored");
    snapshot.verify_and_restore(&restored_path);
    let (server, restored) =
        deployment::NamedInstance::open(restored_path, "work", instance.owner.clone());
    assert_eq!(
        restored.issue(&["show", "work/default/1"])["issue_id"],
        root_id
    );
    assert_eq!(restored.issue(&["show", reference])["issue_id"], sibling_id);
    assert_eq!(
        restored.issue(&["show", reference])["title"],
        "sibling agent edited"
    );
    assert_eq!(create(&restored, "work/ops-7", "sibling agent"), sibling);

    let declaration = serde_json::to_value(
        shunt::runner_declaration::Declaration::local_command().with_enabled_agents(Some(vec![
            format!("work/default/{workflow}/{QUEUE_INITIAL}")
                .parse()
                .unwrap(),
        ])),
    )
    .unwrap();
    let origin = &restored.origin;
    let availability = |deadline| {
        BufReader::new(
            declarations::connect_work(origin, RUNNER, &declaration, deadline)
                .error_for_status()
                .unwrap(),
        )
    };
    blockers::assert_no_offer(availability(Duration::from_millis(250)));
    let hold = read(&restored, &["restore", "status"]);
    assert!(hold["restore_id"].is_string());
    let mut stream = availability(WAIT);
    assert!(
        command_at(
            &restored,
            &[
                "restore",
                "activate",
                hold["restore_id"].as_str().unwrap(),
                "--original-fenced"
            ]
        )
        .status
        .success()
    );
    let offer = frame(&mut stream);
    let run: Value = declarations::register(origin, Uuid::new_v4(), &offer)
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let run_id = run["run_id"].as_str().unwrap();
    let key = run["run_key"].as_str().unwrap();
    let execution = Uuid::new_v4();
    quarantine::post(
        &format!("{origin}/v1/runs/{run_id}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let queue: Value = http()
        .get(format!("{origin}/v1/agents/{run_id}/queue"))
        .bearer_auth(key)
        .query(&[("execution_id", execution)])
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(queue.as_array().unwrap().len(), 1);
    assert_eq!(queue[0]["issue"], own_agent["issue_id"]);
    let old = http()
        .get(format!("{}/v1/activity?snapshot=true", restored.url))
        .bearer_auth(actor_key.as_str())
        .send()
        .unwrap();
    assert_eq!(old.status(), 403);
    let actor_root = temp.path().join("new-actor");
    fs::create_dir(&actor_root).unwrap();
    let restored_key = activation::named_actor(&restored, &actor_root);
    check_actor(&restored.url, &restored_key);

    drop(stream);
    activity::stop_activity_server(server);
    let db = rusqlite::Connection::open_with_flags(
        restored.database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let history: Vec<(String, String, u32, String)> = db
        .prepare(
            "SELECT p.id,p.name,a.definition_revision,a.actor FROM projects p JOIN activity a
         ON a.project_id=p.id AND a.kind='project_created' ORDER BY a.sequence",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        history,
        [
            (
                "default".into(),
                "default".into(),
                WORKFLOW_REVISION,
                "server".into()
            ),
            (
                "ops-7".into(),
                name.into(),
                graph["revision"].as_u64().unwrap() as u32,
                "user".into()
            )
        ]
    );
}

#[test]
fn owner_issue_create_shares_receipts_across_qualified_cli_and_http() {
    let root = tempfile::tempdir().unwrap();
    let (server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let actor = activation::named_actor(&instance, root.path());
    let selected = format!("{url}/v1/projects/default/issues");
    let other = format!("{url}/v1/projects/other/issues");
    let post = |path: &str, key: &str, body: &Value| {
        http()
            .post(path)
            .bearer_auth(key)
            .json(body)
            .send()
            .unwrap()
    };
    let receipt = |response: reqwest::blocking::Response| -> Value {
        response.error_for_status().unwrap().json().unwrap()
    };
    let task = |text| json!({"title":text,"request_id":Uuid::new_v4()});

    let parent = instance.issue(&["create", "--title", "parent"]);
    let request_id = Uuid::new_v4().to_string();
    let create = |project: &str, blocked_by: &str| {
        instance
            .cli()
            .args([
                "--project",
                project,
                "issue",
                "create",
                "--title",
                "child",
                "--request-id",
                &request_id,
                "--blocked-by",
                blocked_by,
            ])
            .output()
            .unwrap()
    };
    let explicit_cli = create("work/default", "work/default/1");
    assert!(explicit_cli.status.success(), "{explicit_cli:?}");
    let child: Value = serde_json::from_slice(&explicit_cli.stdout).unwrap();
    let same = json!({"title":"child","request_id":request_id,"blocked_by":[parent["issue_id"]]});
    assert_eq!(
        receipt(post(
            &selected,
            &instance.owner,
            &json!({"title":"child","request_id":request_id,"blocked_by":["1"]})
        )),
        child
    );
    assert_eq!(receipt(post(&selected, &instance.owner, &same)), child);

    let fresh = task("denied fresh issue");
    for body in [&same, &fresh] {
        assert_eq!(post(&other, &instance.owner, body).status(), 404);
        for key in [RUNNER, actor.as_str()] {
            assert_eq!(post(&selected, key, body).status(), 403);
            assert_eq!(post(&other, key, body).status(), 403);
        }
    }
    let wrong_cli = create("work/other", "1");
    assert!(
        !wrong_cli.status.success() && wrong_cli.stdout.is_empty(),
        "{wrong_cli:?}"
    );
    assert!(String::from_utf8_lossy(&wrong_cli.stderr).contains("HTTP 404"));
    let children = instance.issue(&["list", "--json"]);
    assert_eq!(children["items"].as_array().unwrap().len(), 2);
    let detail = instance.issue(&["show", "work/default/2"]);
    assert_eq!(detail["blockers"][0]["issue_id"], parent["issue_id"]);
    assert_eq!(detail["version"], 1);

    let scoped_api = task("scoped API issue");
    let third = receipt(post(&selected, &instance.owner, &scoped_api));
    let cli_retry = instance.issue(&[
        "create",
        "--title",
        "scoped API issue",
        "--request-id",
        scoped_api["request_id"].as_str().unwrap(),
    ]);
    assert_eq!(cli_retry, third);
    assert_eq!(
        instance.issue(&["show", "3"])["issue_id"],
        third["issue_id"]
    );
    activity::stop_activity_server(server);
    let db = rusqlite::Connection::open(instance.database()).unwrap();
    let counts: (i64, i64) = db.query_row(
        "SELECT (SELECT count(*) FROM issues), (SELECT count(*) FROM activity WHERE kind='issue_created')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (3, 3));
}

#[test]
fn issue_discovery_lists_and_filters_existing_records_through_the_cli() {
    let root = tempfile::tempdir().unwrap();
    let starter_done = WorkflowStateId::DONE.as_str();
    let starter_active = WorkflowStateId::IMPLEMENT.as_str();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let empty = json!({"items":[], "next_cursor":null});
    assert_eq!(instance.issue(&["list", "--json"]), empty);
    assert_eq!(
        issue_text(&instance, &["list"]),
        "No issues on this page.\n"
    );
    assert_eq!(instance.issue(&["list", "--json", "--number", "1"]), empty);

    let first = blockers::named_new_issue(&instance, "Read protocol notes");
    let second = blockers::named_new_issue(&instance, "Repair %_ & + routing");
    let imported_revision = instance.install_default_workflow(queue_definition())["revision"]
        .as_u64()
        .unwrap();
    let imported_revision_arg = imported_revision.to_string();
    let actor = activation::named_actor(&instance, root.path());
    let third = instance.issue(&["create", "--title", "Repair intake"])["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    instance.set_policy(
        1,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#,
    );
    blockers::named_complete(&instance, &actor, &second);

    let summary = instance.issue(&["list", "--json", "--search", "rEPair %_ & +"]);
    let detail = instance.issue(&["show", &second]);
    assert_eq!(
        summary,
        json!({"items":[{
            "issue_id":second, "number":detail["number"], "title":detail["title"],
            "version":detail["version"], "workflow_revision":WORKFLOW_REVISION, "workflow_state":starter_done
        }], "next_cursor":null})
    );
    assert_eq!(
        instance.issue(&["list", "--json", "--number", "2"]),
        summary
    );
    assert_eq!(
        instance.issue(&["list", "--json", "--search", "%_ missing"]),
        empty
    );
    assert_eq!(
        instance.issue(&[
            "list",
            "--json",
            "--search",
            "repair",
            "--state",
            starter_done
        ])["items"],
        summary["items"]
    );
    // Both states display as Done, but their UUIDs identify separate queues.
    let imported = json!([{"issue_id":third,"number":3,"title":"Repair intake","version":1,
                           "workflow_revision":imported_revision,"workflow_state":QUEUE_INITIAL}]);
    assert_eq!(
        instance.issue(&["list", "--json", "--search", "repair"])["items"],
        json!([summary["items"][0], imported[0]])
    );
    assert_eq!(
        instance.issue(&[
            "list",
            "--json",
            "--search",
            "repair",
            "--state",
            QUEUE_INITIAL,
            "--workflow-revision",
            &imported_revision_arg
        ])["items"],
        imported
    );
    assert_eq!(
        instance.issue(&[
            "list",
            "--json",
            "--state",
            starter_done,
            "--workflow-revision",
            &imported_revision_arg
        ]),
        empty
    );

    let page = instance.issue(&["list", "--json", "--limit", "2"]);
    assert_eq!(page["items"][0]["issue_id"], first);
    assert_eq!(page["items"][1]["issue_id"], second);
    let cursor = page["next_cursor"].as_str().unwrap();
    let human = issue_text(&instance, &["list", "--limit", "2"]);
    let mut lines = human.lines();
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        ["REFERENCE", "STATE", "TITLE"]
    );
    assert_eq!(
        lines.next(),
        Some(format!("work/default/1  {starter_active}  \"Read protocol notes\"").as_str())
    );
    assert_eq!(
        lines.next(),
        Some(format!("work/default/2  {starter_done}  \"Repair %_ & + routing\"").as_str())
    );
    assert_eq!(
        lines.next().unwrap(),
        format!("Next --cursor value: {cursor:?}")
    );
    assert_eq!(lines.next(), None);
    let later = blockers::named_new_issue(&instance, "Added after the first page");
    let observation = activation::named_observation(&instance, &actor, &third);
    quarantine::post(&format!("{}/v1/integration/projects/default/issues/{third}/transition/activate", instance.url), &actor,
        json!({"base_version":observation["version"],"workflow_revision":observation["workflow_revision"]})).error_for_status().unwrap();
    let tail = instance.issue(&["list", "--json", "--limit", "2", "--cursor", cursor]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["issue_id"], third);
    assert_eq!(tail["items"][0]["workflow_state"], QUEUE_BUILD);
    assert_eq!(tail["items"][0]["version"], 2);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        issue_text(&instance, &["list", "--limit", "2", "--cursor", cursor]),
        format!(
            "     REFERENCE  {:36}  TITLE\nwork/default/3  {QUEUE_BUILD}  \"Repair intake\"\n",
            "STATE"
        )
    );
    assert_eq!(
        instance.issue(&["list", "--json", "--number", "3", "--cursor", cursor]),
        tail
    );
    for number in ["1", "2", "4"] {
        assert_eq!(
            instance.issue(&["list", "--json", "--number", number, "--cursor", cursor]),
            empty
        );
    }
    assert_eq!(
        instance.issue(&["list", "--json"])["items"][3]["issue_id"],
        later
    );
    assert_eq!(instance.issue(&["show", &second]), detail);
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

    let display = issue_text(&instance, &["list"]);
    let prefix = "Read first \u{1b}[2J\u{8}\u{202e} ";
    let suffix = "é".repeat(80 - prefix.chars().count());
    let starter_active = WorkflowStateId::IMPLEMENT.as_str();
    assert_eq!(
        display,
        format!(
            "     REFERENCE  {:36}  TITLE\nwork/default/1  {starter_active}  \"Read first \\u{{1b}}[2J\\u{{8}}\\u{{202e}} {suffix}\"…\n",
            "STATE"
        )
    );
    let page = instance.issue(&["list", "--json"]);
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
    let help = issue_text(&instance, &["list", "--help"]);
    assert!(help.contains("--json") && help.contains("Print the page as JSON"));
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
fn issue_discovery_bounds_sparse_pages_and_denies_nonowners() {
    let root = tempfile::tempdir().unwrap();
    let (_server, instance) = deployment::NamedInstance::start(root.path(), "work");
    let url = &instance.url;
    let origin = &instance.origin;
    let actor = activation::named_actor(&instance, root.path());
    let path = format!("{url}/v1/projects/default/issues");
    let api = http();
    for i in 1..=129 {
        let task = if i == 129 { "rare word" } else { "ordinary" };
        api.post(&path)
            .bearer_auth(&instance.owner)
            .json(&json!({"title":task, "request_id":Uuid::new_v4()}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let page = instance.issue(&["list", "--json", "--search", "rare"]);
    assert_eq!(page["items"], json!([]));
    let cursor = page["next_cursor"].as_str().unwrap();
    assert_eq!(
        issue_text(&instance, &["list", "--search", "rare"]),
        format!("No issues on this page.\nNext --cursor value: {cursor:?}\n")
    );
    let tail = instance.issue(&["list", "--json", "--search", "rare", "--cursor", cursor]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["number"], 129);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        instance.issue(&["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        32
    );

    // The runner credential, an admitted run key and the external
    // workflow actor credential all have narrower authority than the owner.
    instance.configure_fixed_runner();
    let (work, offer) = instance.launch_default_agent();
    let key = offer["run_key"].as_str().unwrap();
    let run = offer["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    quarantine::post(
        &format!("{origin}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let parent = instance.issue(&["list", "--json", "--number", "1"])["items"][0]["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    declarations::claim_fixture(origin, run, key, execution);
    assert!(instance.issue(&["show", &parent])["claim"].is_object());
    let proposed: Value = quarantine::post(
        &quarantine::proposal_path(origin, run),
        key,
        json!({"title":"proposed issue","execution_id":execution,"request_id":Uuid::new_v4()}),
    )
    .error_for_status()
    .unwrap()
    .json()
    .unwrap();
    let child = proposed["issue_id"].as_str().unwrap();
    drop(work);
    let path = format!("{url}/v1/projects/default/issues");
    assert_eq!(
        api.get(format!("{url}/v1/projects/other/issues"))
            .bearer_auth(&instance.owner)
            .query(&[("cursor", cursor)])
            .send()
            .unwrap()
            .status(),
        404
    );
    let unentered = instance.issue(&["list", "--json", "--number", "130"]);
    assert_eq!(unentered["items"][0]["issue_id"], child);
    assert!(unentered["items"][0]["workflow_state"].is_null());
    assert_eq!(
        issue_text(&instance, &["list", "--number", "130"]),
        "       REFERENCE  STATE  TITLE\nwork/default/130  -      \"proposed issue\"\n"
    );
    for key in [
        None,
        Some("unknown"),
        Some(RUNNER),
        Some(actor.as_str()),
        Some(key),
    ] {
        let req = api.get(&path).query(&[("search", "rare")]);
        let response = match key {
            Some(key) => req.bearer_auth(key),
            None => req,
        }
        .send()
        .unwrap();
        assert_eq!(response.status(), 403);
        assert!(!response.text().unwrap().contains("rare"));
    }

    assert_eq!(
        api.get(&path)
            .query(&[("limit", "malformed")])
            .bearer_auth(&actor)
            .send()
            .unwrap()
            .status(),
        403
    );
    let oversized = "é".repeat(129);
    for (name, value) in [
        ("limit", "0"),
        ("limit", "33"),
        ("limit", "invalid"),
        ("cursor", "arbitrary"),
        ("cursor", "default.129.129"),
        ("cursor", "default.1.131"),
        ("number", "0"),
        ("state", ""),
        ("workflow_revision", "0"),
        ("search", ""),
        ("search", &oversized),
        ("project", "sibling"),
    ] {
        assert_eq!(
            api.get(&path)
                .bearer_auth(&instance.owner)
                .query(&[(name, value)])
                .send()
                .unwrap()
                .status(),
            422,
            "{name}"
        );
    }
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
    http()
        .put(format!("{project_path}/ops/states/{state}/agent-pairs"))
        .bearer_auth(instance.owner.as_str())
        .json(&json!({"base_revision":0,"pairs":[shunt::protocol::FIXED_CHOICE]}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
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
    let denied_comment = run_cmd(&[
        "issue",
        "comment",
        "work/ops/1",
        "--body",
        "denied",
        "--blind",
    ]);
    assert!(!denied_comment.status.success());
    assert!(String::from_utf8_lossy(&denied_comment.stderr).contains("HTTP 409"));
    let note = value(&[
        "issue",
        "comment",
        "work/ops/2",
        "--body",
        "numbered note",
        "--blind",
    ]);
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
