use super::blockers::{complete, new_issue};
use super::*;

#[test]
fn issue_show_explains_how_to_find_the_issue_uuid() {
    let help = command()
        .args(["issue", "show", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("Opaque issue UUID"));
    assert!(help.contains("issue list --number N"));

    for server in [vec![], vec!["--server", "http://127.0.0.1:8123"]] {
        let invalid = command()
            .args(server)
            .args(["issue", "show", "1"])
            .output()
            .unwrap();
        assert_eq!(invalid.status.code(), Some(2));
        let error = String::from_utf8(invalid.stderr).unwrap();
        assert!(error.contains("expected an issue UUID"));
        assert!(error.contains("issue list --number N"));
    }
}

#[test]
fn issue_discovery_lists_and_filters_existing_records_through_the_cli() {
    let f = Fixture::new();
    let workflow = f.root.path().join("workflow.json");
    fs::write(
        &workflow,
        json!({
            "revision": 13,
            "initial": "done",
            "states": {"done":"external_wait","build":"work","shipped":"terminal"},
            "actions": [
                {"id":"activate","from":"done","to":"build","actors":["external:tracer"]},
                {"id":"complete","from":"build","to":"shipped","actors":["run"]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let (_server, url) = f.server_with_workflow("", "127.0.0.1:0", Some(&workflow));
    let empty = json!({"items":[], "next_cursor":null});
    assert_eq!(cli(&url, &["list"]), empty);
    assert_eq!(cli(&url, &["list", "--number", "1"]), empty);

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
    complete(&url, &second);

    let summary = cli(&url, &["list", "--search", "rEPair %_ & +"]);
    let detail = cli(&url, &["show", &second]);
    assert_eq!(
        summary,
        json!({"items":[{
            "issue_id":second, "number":detail["number"], "task":detail["task"],
            "version":detail["version"], "workflow_revision":2, "workflow_state":"done"
        }], "next_cursor":null})
    );
    assert_eq!(cli(&url, &["list", "--number", "2"]), summary);
    assert_eq!(cli(&url, &["list", "--search", "%_ missing"]), empty);
    assert_eq!(
        cli(&url, &["list", "--search", "repair", "--state", "done"])["items"],
        json!([
            summary["items"][0],
            {"issue_id":third, "number":3, "task":"Repair intake", "version":1,
             "workflow_revision":13, "workflow_state":"done"}
        ])
    );
    assert_eq!(
        cli(
            &url,
            &["list", "--state", "done", "--workflow-revision", "13"]
        )["items"][0]["issue_id"],
        third
    );

    let page = cli(&url, &["list", "--limit", "2"]);
    assert_eq!(page["items"][0]["issue_id"], first);
    assert_eq!(page["items"][1]["issue_id"], second);
    let cursor = page["next_cursor"].as_str().unwrap();
    let later = new_issue(&url, "Added after the first page");
    let activate = command()
        .env("SHUNT_EXTERNAL_KEY", EXTERNAL)
        .args([
            "--server",
            &url,
            "workflow",
            "take",
            &third,
            "activate",
            "--base-version",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        activate.status.success(),
        "{}",
        String::from_utf8_lossy(&activate.stderr)
    );
    let tail = cli(&url, &["list", "--limit", "2", "--cursor", cursor]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["issue_id"], third);
    assert_eq!(tail["items"][0]["workflow_state"], "build");
    assert_eq!(tail["items"][0]["version"], 2);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(
        cli(&url, &["list", "--number", "3", "--cursor", cursor]),
        tail
    );
    for number in ["1", "2", "4"] {
        assert_eq!(
            cli(&url, &["list", "--number", number, "--cursor", cursor]),
            empty
        );
    }
    assert_eq!(cli(&url, &["list"])["items"][3]["issue_id"], later);
    assert_eq!(cli(&url, &["show", &second]), detail);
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
    let page = cli(&url, &["list", "--search", "rare"]);
    assert_eq!(page["items"], json!([]));
    let cursor = page["next_cursor"].as_str().unwrap();
    let tail = cli(&url, &["list", "--search", "rare", "--cursor", cursor]);
    assert_eq!(tail["items"].as_array().unwrap().len(), 1);
    assert_eq!(tail["items"][0]["number"], 129);
    assert!(tail["next_cursor"].is_null());
    assert_eq!(cli(&url, &["list"])["items"].as_array().unwrap().len(), 32);

    // The runner credential, an admitted run key and the external
    // workflow actor credential all have narrower authority than the owner.
    let (_stream, offer) = assignment(&url);
    let key = offer["run_key"].as_str().unwrap();
    let run = offer["run_id"].as_str().unwrap();
    let execution = Uuid::new_v4().to_string();
    quarantine::post(
        &format!("{url}/v1/runs/{run}/start"),
        key,
        json!({"execution_id":execution}),
    )
    .error_for_status()
    .unwrap();
    let proposed = quarantine::run_cli(
        &url,
        key,
        &[
            "propose",
            run,
            "--execution-id",
            &execution,
            "--task",
            "proposed issue",
        ],
    );
    let unentered = cli(&url, &["list", "--number", "130"]);
    assert_eq!(unentered["items"][0]["issue_id"], proposed["issue_id"]);
    assert!(unentered["items"][0]["workflow_state"].is_null());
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
        ("cursor", "129.129"),
        ("cursor", "1.131"),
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
