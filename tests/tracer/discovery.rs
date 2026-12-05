use super::activity::{QUEUE_BUILD, QUEUE_INITIAL, install_policy, queue_workflow, take};
use super::blockers::new_issue;
use super::*;
use shunt::workflow::{WORKFLOW_REVISION, WorkflowStateId};

fn issue_command(url: &str, args: &[&str]) -> std::process::Output {
    command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", url, "issue"])
        .args(args)
        .output()
        .unwrap()
}

fn issue_text(url: &str, args: &[&str]) -> String {
    let output = issue_command(url, args);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty());
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn issue_numbers_use_the_selected_project_and_preserve_uuid_parsing() {
    let left = Fixture::new();
    let right = Fixture::new();
    let (_left, left_url) = left.server("");
    let (_right, right_url) = right.server("");
    let left_id = new_issue(&left_url, "first in left project");
    let right_id = new_issue(&right_url, "first in right project");
    let left_second = new_issue(&left_url, "only in left project");
    assert_ne!(left_id, right_id);

    for (url, id) in [(&left_url, &left_id), (&right_url, &right_id)] {
        let expected = cli(url, &["show", id]);
        assert_eq!(expected["number"], 1);
        let output = issue_command(url, &["show", "1"]);
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
        assert_eq!(cli(url, &["show", "default/1"]), expected);
        let simple = id.replace('-', "");
        assert_eq!(cli(url, &["show", &simple]), expected);
    }
    assert_eq!(cli(&left_url, &["show", "2"])["issue_id"], left_second);
    let missing = issue_command(&right_url, &["show", "2"]);
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("issue number 2 was not found in the configured project")
    );

    // This valid simple UUID also parses as decimal 1. Keep its UUID meaning.
    let numeric_uuid = "00000000000000000000000000000001";
    let missing = issue_command(&left_url, &["show", numeric_uuid]);
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("HTTP 404"));

    let wrong_project = issue_command(&left_url, &["show", "other/1"]);
    assert!(!wrong_project.status.success() && wrong_project.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong_project.stderr).contains("unknown project"));

    for value in [
        "0",
        "9223372036854775808",
        "1%2f2",
        "/1",
        "default/",
        "default/0",
        "default/9223372036854775808",
        "default/+1",
    ] {
        let invalid = issue_command(&left_url, &["show", value]);
        assert_eq!(invalid.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&invalid.stderr).contains("expected a positive issue number")
        );
    }
    let help = issue_command(&left_url, &["show", "--help"]);
    assert!(help.status.success());
    assert!(
        String::from_utf8_lossy(&help.stdout)
            .contains("Issue UUID, project/number, or number in the configured project")
    );
}

#[test]
fn issue_link_commands_resolve_number_operands_before_writing() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let prerequisite = new_issue(&url, "prerequisite");
    let dependent = new_issue(&url, "dependent");
    let missing = issue_command(
        &url,
        &[
            "create",
            "--task",
            "do not create",
            "--blocked-by",
            "1",
            "--blocks",
            "99",
        ],
    );
    assert!(!missing.status.success() && missing.stdout.is_empty());
    let error = String::from_utf8_lossy(&missing.stderr);
    assert!(error.contains("resolve --blocks") && error.contains("issue number 99"));
    assert_eq!(
        cli(&url, &["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let created = issue_command(
        &url,
        &[
            "create",
            "--task",
            "linked issue",
            "--blocked-by",
            "default/1",
            "--blocks",
            &dependent,
        ],
    );
    assert!(created.status.success(), "{:?}", created);
    assert_eq!(
        String::from_utf8_lossy(&created.stderr),
        format!("Resolved --blocked-by issue reference default/1 to {prerequisite}\n")
    );
    let body: Value = serde_json::from_slice(&created.stdout).unwrap();
    let linked = body["issue_id"].as_str().unwrap();
    assert_eq!(
        cli(&url, &["show", "3"])["blockers"][0]["issue_id"],
        prerequisite
    );
    assert_eq!(cli(&url, &["show", "2"])["blockers"][0]["issue_id"], linked);

    for verb in ["block", "unblock"] {
        let help = issue_command(&url, &[verb, "--help"]);
        assert!(help.status.success());
        let help = String::from_utf8_lossy(&help.stdout);
        assert!(help.contains(&format!("shunt issue {verb} [OPTIONS] <BLOCKER> <BLOCKED>")));
        assert!(help.contains("Prerequisite issue") && help.contains("Dependent issue"));
    }
    let removed = issue_command(&url, &["unblock", "1", "3"]);
    assert!(
        removed.status.success() && removed.stdout.is_empty(),
        "{:?}",
        removed
    );
    assert_eq!(
        String::from_utf8_lossy(&removed.stderr),
        format!(
            "Resolved blocker issue number 1 to {prerequisite}\nResolved blocked issue number 3 to {linked}\n"
        )
    );
    assert_eq!(cli(&url, &["show", "3"])["blockers"], json!([]));

    let added = issue_command(&url, &["block", "1", linked]);
    assert!(
        added.status.success() && added.stdout.is_empty(),
        "{added:?}"
    );
    let blocked = cli(&url, &["show", "3"]);
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["blockers"][0]["issue_id"], prerequisite);
    assert_eq!(cli(&url, &["show", "1"])["blockers"], json!([]));
    let retried = issue_command(&url, &["block", &prerequisite, "3"]);
    assert!(
        retried.status.success() && retried.stdout.is_empty(),
        "{retried:?}"
    );
    assert_eq!(cli(&url, &["show", "3"]), blocked);
    let removed = issue_command(&url, &["unblock", &prerequisite, linked]);
    assert!(
        removed.status.success() && removed.stdout.is_empty(),
        "{removed:?}"
    );
    assert_eq!(cli(&url, &["show", "3"])["blockers"], json!([]));

    let alias = issue_command(&url, &["duplicate", "add", "3", "1"]);
    assert!(
        alias.status.success() && alias.stdout.is_empty(),
        "{:?}",
        alias
    );
    assert_eq!(
        String::from_utf8_lossy(&alias.stderr),
        format!(
            "Resolved alias issue number 3 to {linked}\nResolved target issue number 1 to {prerequisite}\n"
        )
    );
    assert_eq!(cli(&url, &["show", "3"])["duplicate_of"], prerequisite);

    for reference in ["3", "default/3"] {
        let run_scoped = command()
            .env("SHUNT_RUN_KEY", "synthetic-run-credential")
            .args([
                "--server",
                &url,
                "issue",
                "block",
                &prerequisite,
                reference,
                "--run-id",
                &Uuid::new_v4().to_string(),
                "--execution-id",
                &Uuid::new_v4().to_string(),
                "--claim-id",
                &Uuid::new_v4().to_string(),
            ])
            .output()
            .unwrap();
        assert!(!run_scoped.status.success() && run_scoped.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&run_scoped.stderr)
                .contains("run-scoped blocker edits require issue UUIDs")
        );
    }
}

#[test]
fn owner_commands_resolve_issue_arguments_without_changing_results() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let id = new_issue(&url, "edit by number");
    let original = cli(&url, &["show", &id]);
    for reference in ["other/1", "default/0"] {
        let rejected = issue_command(
            &url,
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
        assert_eq!(cli(&url, &["show", &id]), original);
    }
    let agent = command()
        .env("SHUNT_USER_KEY", USER)
        .env("SHUNT_RUN_KEY", "synthetic-run-credential")
        .args(["--server", &url, "issue", "show", "default/1"])
        .output()
        .unwrap();
    assert!(!agent.status.success() && agent.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&agent.stderr)
            .contains("agent issue commands require an issue UUID")
    );

    let changed = issue_command(
        &url,
        &[
            "edit",
            "default/1",
            "--task",
            "updated",
            "--base-version",
            "1",
        ],
    );
    assert!(changed.status.success() && changed.stdout.is_empty() && changed.stderr.is_empty());
    assert_eq!(cli(&url, &["show", &id])["task"], "updated");
    cli(&url, &["comment", "1", "--body", "owner note", "--blind"]);
    assert_eq!(cli(&url, &["comments", "1"]), cli(&url, &["comments", &id]));

    let proof = f.root.path().join("proof");
    fs::write(&proof, "local evidence").unwrap();
    let artifact = |args: &[&str]| {
        let output = command()
            .env("SHUNT_USER_KEY", USER)
            .args(["--server", &url, "artifact"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert!(output.stderr.is_empty());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let receipt = artifact(&[
        "upload",
        "1",
        "proof",
        proof.to_str().unwrap(),
        "--base-version",
        "3",
    ]);
    assert_eq!(artifact(&["current", "default/1", "proof"]), receipt);
}

#[test]
fn live_owner_catalog_keeps_project_creation_unavailable() {
    let fixture = Fixture::new();
    let (_server, url) = fixture.server("");
    let output = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", &url, "project", "list"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let projects: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(projects["items"].as_array().unwrap().len(), 1);
    assert_eq!(projects["items"][0]["id"], "default");
    assert_eq!(projects["items"][0]["name"], "default");
    assert_eq!(
        http()
            .post(format!("{url}/v1/projects"))
            .bearer_auth(USER)
            .json(&json!({
                "id":"sibling","name":"Sibling",
                "workflow_id":projects["items"][0]["default_workflow_id"],
                "workflow_revision":WORKFLOW_REVISION
            }))
            .send()
            .unwrap()
            .status(),
        405
    );
}

#[test]
fn owner_issue_create_shares_receipts_across_collection_paths() {
    let fixture = Fixture::new();
    let (server, url) = fixture.server("");
    let local = format!("{url}/v1/issues");
    let selected = format!("{url}/v1/projects/default/issues");
    let other = format!("{url}/v1/projects/other/issues");
    let post = |path: &str, key, body: &Value| {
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
    let task = |text| json!({"task":text,"request_id":Uuid::new_v4()});

    let parent = cli(&url, &["create", "--task", "parent"]);
    let request_id = Uuid::new_v4().to_string();
    let create = |project: &str| {
        command()
            .env("SHUNT_USER_KEY", USER)
            .args([
                "--server",
                &url,
                "--project",
                project,
                "issue",
                "create",
                "--task",
                "child",
                "--request-id",
                &request_id,
                "--blocked-by",
                "default/1",
            ])
            .output()
            .unwrap()
    };
    let explicit_cli = create("default");
    assert!(explicit_cli.status.success(), "{explicit_cli:?}");
    let child: Value = serde_json::from_slice(&explicit_cli.stdout).unwrap();
    let same = json!({"task":"child","request_id":request_id,"blocked_by":[parent["issue_id"]]});
    assert_eq!(receipt(post(&local, USER, &same)), child);
    assert_eq!(receipt(post(&selected, USER, &same)), child);

    let fresh = task("denied fresh issue");
    for body in [&same, &fresh] {
        assert_eq!(post(&other, USER, body).status(), 404);
        for key in [RUNNER, EXTERNAL] {
            assert_eq!(post(&selected, key, body).status(), 403);
            assert_eq!(post(&other, key, body).status(), 403);
        }
    }
    let wrong_cli = create("other");
    assert!(
        !wrong_cli.status.success() && wrong_cli.stdout.is_empty(),
        "{wrong_cli:?}"
    );
    assert!(String::from_utf8_lossy(&wrong_cli.stderr).contains("unknown project"));
    let children = cli(&url, &["list", "--json"]);
    assert_eq!(children["items"].as_array().unwrap().len(), 2);
    let detail = cli(&url, &["show", "default/2"]);
    assert_eq!(detail["blockers"][0]["issue_id"], parent["issue_id"]);
    assert_eq!(detail["version"], 1);

    let scoped_api = task("scoped API issue");
    let unscoped_api = task("unscoped API issue");
    let third = receipt(post(&selected, USER, &scoped_api));
    let fourth = receipt(post(&local, USER, &unscoped_api));
    assert_eq!(receipt(post(&local, USER, &scoped_api)), third);
    assert_eq!(receipt(post(&selected, USER, &unscoped_api)), fourth);
    assert_eq!(cli(&url, &["show", "3"])["issue_id"], third["issue_id"]);
    assert_eq!(cli(&url, &["show", "4"])["issue_id"], fourth["issue_id"]);

    drop(server);
    let db = rusqlite::Connection::open(&fixture.db).unwrap();
    let counts: (i64, i64) = db.query_row(
        "SELECT (SELECT count(*) FROM issues), (SELECT count(*) FROM activity WHERE kind='issue_created')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(counts, (4, 4));
}

#[test]
fn issue_discovery_lists_and_filters_existing_records_through_the_cli() {
    let f = Fixture::new();
    let workflow = queue_workflow(&f);
    let starter_done = WorkflowStateId::DONE.as_str();
    let starter_active = WorkflowStateId::IMPLEMENT.as_str();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&workflow));
    let empty = json!({"items":[], "next_cursor":null});
    assert_eq!(cli(&url, &["list", "--json"]), empty);
    assert_eq!(issue_text(&url, &["list"]), "No issues on this page.\n");
    assert_eq!(cli(&url, &["list", "--json", "--number", "1"]), empty);

    let first = new_issue(&url, "Read protocol notes");
    let second = new_issue(&url, "Repair %_ & + routing");
    let third = cli(
        &url,
        &[
            "create",
            "--task",
            "Repair intake",
            "--workflow-revision",
            "13",
        ],
    )["issue_id"]
        .as_str()
        .unwrap()
        .to_owned();
    install_policy(
        &url,
        r#"package shunt.routing
destination := {"kind":"external_actor","actor":"tracer"}
"#,
    );
    take(&url, &second, "complete");

    let summary = cli(&url, &["list", "--json", "--search", "rEPair %_ & +"]);
    let detail = cli(&url, &["show", &second]);
    assert_eq!(
        summary,
        json!({"items":[{
            "issue_id":second, "number":detail["number"], "task":detail["task"],
            "version":detail["version"], "workflow_revision":WORKFLOW_REVISION, "workflow_state":starter_done
        }], "next_cursor":null})
    );
    assert_eq!(cli(&url, &["list", "--json", "--number", "2"]), summary);
    assert_eq!(
        cli(&url, &["list", "--json", "--search", "%_ missing"]),
        empty
    );
    assert_eq!(
        cli(
            &url,
            &[
                "list",
                "--json",
                "--search",
                "repair",
                "--state",
                starter_done
            ]
        )["items"],
        summary["items"]
    );
    // Both states display as Done, but their UUIDs identify separate queues.
    let imported = json!([{"issue_id":third,"number":3,"task":"Repair intake","version":1,
                           "workflow_revision":13,"workflow_state":QUEUE_INITIAL}]);
    assert_eq!(
        cli(&url, &["list", "--json", "--search", "repair"])["items"],
        json!([summary["items"][0], imported[0]])
    );
    assert_eq!(
        cli(
            &url,
            &[
                "list",
                "--json",
                "--search",
                "repair",
                "--state",
                QUEUE_INITIAL,
                "--workflow-revision",
                "13"
            ]
        )["items"],
        imported
    );
    assert_eq!(
        cli(
            &url,
            &[
                "list",
                "--json",
                "--state",
                starter_done,
                "--workflow-revision",
                "13"
            ]
        ),
        empty
    );

    let page = cli(&url, &["list", "--json", "--limit", "2"]);
    assert_eq!(page["items"][0]["issue_id"], first);
    assert_eq!(page["items"][1]["issue_id"], second);
    let cursor = page["next_cursor"].as_str().unwrap();
    let human = issue_text(&url, &["list", "--limit", "2"]);
    let mut lines = human.lines();
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        ["NUMBER", "STATE", "TASK"]
    );
    assert_eq!(
        lines.next(),
        Some(format!("     1  {starter_active}  \"Read protocol notes\"").as_str())
    );
    assert_eq!(
        lines.next(),
        Some(format!("     2  {starter_done}  \"Repair %_ & + routing\"").as_str())
    );
    assert_eq!(
        lines.next().unwrap(),
        format!("Next --cursor value: {cursor:?}")
    );
    assert_eq!(lines.next(), None);
    let later = new_issue(&url, "Added after the first page");
    take(&url, &third, "activate");
    let tail = cli(
        &url,
        &["list", "--json", "--limit", "2", "--cursor", cursor],
    );
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["issue_id"], third);
    assert_eq!(tail["items"][0]["workflow_state"], QUEUE_BUILD);
    assert_eq!(tail["items"][0]["version"], 2);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        issue_text(&url, &["list", "--limit", "2", "--cursor", cursor]),
        format!(
            "NUMBER  {:36}  TASK\n     3  {QUEUE_BUILD}  \"Repair intake\"\n",
            "STATE"
        )
    );
    assert_eq!(
        cli(
            &url,
            &["list", "--json", "--number", "3", "--cursor", cursor]
        ),
        tail
    );
    for number in ["1", "2", "4"] {
        assert_eq!(
            cli(
                &url,
                &["list", "--json", "--number", number, "--cursor", cursor]
            ),
            empty
        );
    }
    assert_eq!(
        cli(&url, &["list", "--json"])["items"][3]["issue_id"],
        later
    );
    assert_eq!(cli(&url, &["show", &second]), detail);
}

#[test]
fn issue_list_shows_a_single_line_preview_and_keeps_the_json_page() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let task = format!(
        "Read\n\tfirst\r\n\u{1b}[2J\u{8}\u{202e} {}",
        "é".repeat(100)
    );
    let id = new_issue(&url, &task);

    let display = issue_text(&url, &["list"]);
    let prefix = "Read first \u{1b}[2J\u{8}\u{202e} ";
    let suffix = "é".repeat(80 - prefix.chars().count());
    let starter_active = WorkflowStateId::IMPLEMENT.as_str();
    assert_eq!(
        display,
        format!(
            "NUMBER  {:36}  TASK\n     1  {starter_active}  \"Read first \\u{{1b}}[2J\\u{{8}}\\u{{202e}} {suffix}\"…\n",
            "STATE"
        )
    );
    let page = cli(&url, &["list", "--json"]);
    let selected = command()
        .env("SHUNT_USER_KEY", USER)
        .args([
            "--server",
            &url,
            "--project",
            "default",
            "issue",
            "list",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(selected.status.success(), "{selected:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&selected.stdout).unwrap(),
        page
    );
    let response: Value = http()
        .get(format!("{url}/v1/projects/default/issues"))
        .bearer_auth(USER)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(page, response);
    assert_eq!(page["items"][0]["issue_id"], id);
    assert_eq!(page["items"][0]["task"], task);
    let help = issue_text(&url, &["list", "--help"]);
    assert!(help.contains("--json") && help.contains("Print the page as JSON"));
    assert!(help.contains("--cursor") && help.contains("using the same filters"));
    let wrong = command()
        .env("SHUNT_USER_KEY", USER)
        .args(["--server", &url, "--project", "other", "issue", "list"])
        .output()
        .unwrap();
    assert!(!wrong.status.success());
    assert!(wrong.stdout.is_empty());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("unknown project"));
}

#[test]
fn issue_discovery_bounds_sparse_pages_and_denies_nonowners() {
    let f = Fixture::new();
    let (_server, url) = f.server("");
    let path = format!("{url}/v1/issues");
    let api = http();
    for i in 1..=129 {
        let task = if i == 129 { "rare word" } else { "ordinary" };
        api.post(&path)
            .bearer_auth(USER)
            .json(&json!({"task":task, "request_id":Uuid::new_v4()}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
    }
    let page = cli(&url, &["list", "--json", "--search", "rare"]);
    assert_eq!(page["items"], json!([]));
    let cursor = page["next_cursor"].as_str().unwrap();
    assert_eq!(
        issue_text(&url, &["list", "--search", "rare"]),
        format!("No issues on this page.\nNext --cursor value: {cursor:?}\n")
    );
    let tail = cli(
        &url,
        &["list", "--json", "--search", "rare", "--cursor", cursor],
    );
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["number"], 129);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        cli(&url, &["list", "--json"])["items"]
            .as_array()
            .unwrap()
            .len(),
        32
    );

    // The runner credential, an admitted run key and the external
    // workflow actor credential all have narrower authority than the owner.
    declarations::install_agent_policy(&url);
    let (work, offer) = declarations::launch_fixture(&url);
    let key = offer["run_key"].as_str().unwrap();
    let run = offer["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4();
    quarantine::post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let claim = declarations::claim_fixture(&url, run, key, execution);
    let proposed: Value = quarantine::post(
        &format!("{url}/v1/agents/{run}/claims/{claim}/proposals"),
        key,
        json!({"task":"proposed issue","execution_id":execution,"request_id":Uuid::new_v4()}),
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
            .bearer_auth(USER)
            .query(&[("cursor", cursor)])
            .send()
            .unwrap()
            .status(),
        404
    );
    let unentered = cli(&url, &["list", "--json", "--number", "130"]);
    assert_eq!(unentered["items"][0]["issue_id"], child);
    assert!(unentered["items"][0]["workflow_state"].is_null());
    assert_eq!(
        issue_text(&url, &["list", "--number", "130"]),
        "NUMBER  STATE  TASK\n   130  -      \"proposed issue\"\n"
    );
    for key in [
        None,
        Some("unknown"),
        Some(RUNNER),
        Some(EXTERNAL),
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
            .bearer_auth(EXTERNAL)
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
                .bearer_auth(USER)
                .query(&[(name, value)])
                .send()
                .unwrap()
                .status(),
            422,
            "{name}"
        );
    }
}
