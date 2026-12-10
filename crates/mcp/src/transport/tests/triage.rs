use super::*;

const ID: &str = "37452734-fef8-482d-838a-fff1232d1414";
const ROOT: &str = "/instances/work/v1/projects/ops/issues";

#[tokio::test]
async fn triage_writes_use_one_scoped_request_and_return_only_public_receipts() {
    // Capture every request, including any unintended preflight or retry.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hits = seen.clone();
    let upstream = Router::new().fallback(move |request: Request<Body>| {
        let hits = hits.clone();
        async move {
            let (parts, body) = request.into_parts();
            assert_eq!(parts.headers["authorization"], "Bearer sk-she-for-test");
            let path = parts.uri.to_string();
            let bytes = to_bytes(body, 128 * 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            hits.lock()
                .unwrap()
                .push((parts.method.to_string(), path.clone(), body.clone()));
            if body["base_version"] == 1 || body["title"] == "conflict" {
                return (StatusCode::CONFLICT, "upstream private conflict").into_response();
            }
            if body["base_version"] == 6 {
                return (StatusCode::FORBIDDEN, "upstream private denial").into_response();
            }
            if body["base_version"] == 7 {
                return (StatusCode::BAD_GATEWAY, "upstream private failure").into_response();
            }
            if path == ROOT {
                if body["title"] == "malformed" {
                    return Json(json!({"token":"private"})).into_response();
                }
                return Json(json!({"issue_id":ID,"token":"private"})).into_response();
            }
            if path.ends_with("/labels") {
                return Json(json!({"version":5,"changed":false,"labels":["private"]}))
                    .into_response();
            }
            StatusCode::NO_CONTENT.into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let api = Api::new(&format!("http://{addr}"), "work", "sk-she-for-test".into()).unwrap();
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let events = Events::open(
        &temp.path().join("events.sqlite"),
        "https://receiver.example",
        api.clone(),
    )
    .unwrap();
    let host = "127.0.0.1:8432";
    let app = router(host.parse().unwrap(), api, Arc::new(events));
    let run = |tool, args: Value| {
        frame(
            &app,
            "tools/call",
            json!({"name":tool,"arguments":args}),
            true,
            host,
            None,
        )
    };
    let catalog = frame(&app, "tools/list", json!({}), true, host, None)
        .await
        .1;
    let catalog = catalog["result"]["tools"].as_array().unwrap();
    for (name, destructive, replayable) in [
        ("create_issue", false, false),
        ("edit_issue_title", true, false),
        ("edit_issue", true, false),
        ("change_issue_label", true, false),
    ] {
        let entry = catalog.iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(entry["annotations"]["readOnlyHint"], false);
        assert_eq!(entry["annotations"]["destructiveHint"], destructive);
        assert_eq!(entry["annotations"]["idempotentHint"], replayable);
        assert_eq!(entry["inputSchema"]["additionalProperties"], false);
        assert!(
            !entry["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("base_version"))
        );
    }

    let input = |name| &catalog.iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    assert_eq!(
        input("edit_issue_title")["required"],
        json!(["project", "issue", "title"])
    );
    assert!(
        input("edit_issue_title")["properties"]
            .get("description")
            .is_none()
    );
    assert_eq!(
        input("edit_issue")["anyOf"],
        json!([{"required":["title"]},{"required":["description"]}])
    );

    // Valid decoded maxima require a frame larger than the default when escaped.
    let title = format!("x{}", "\0".repeat(8191));
    let description = "\0".repeat(8192);
    let create = json!({"project":"ops","title":title,"description":description,"request_id":ID});
    let create_body = json!({"title":title,"description":description,"request_id":ID,"blocks":[],"blocked_by":[],"duplicate_of":null});
    let mut selected = create.clone();
    selected["workflow_id"] = json!(ID);
    let mut selected_body = create_body.clone();
    selected_body["workflow_id"] = json!(ID);
    let edit = json!({"project":"ops","issue":"13","title":title,"base_version":4});
    let combined = json!({"project":"ops","issue":"13","title":title,"description":description,"base_version":4});
    let label =
        json!({"project":"ops","issue":ID,"base_version":5,"label":"Égalité","operation":"remove"});
    for (name, args, method, path, wire, receipt) in [
        (
            "create_issue",
            create.clone(),
            "POST",
            ROOT.to_owned(),
            create_body.clone(),
            json!({"issue_id":ID}),
        ),
        // Caller explicitly replays original creation, not a second automatic request.
        (
            "create_issue",
            create.clone(),
            "POST",
            ROOT.to_owned(),
            create_body,
            json!({"issue_id":ID}),
        ),
        (
            "create_issue",
            selected,
            "POST",
            ROOT.to_owned(),
            selected_body,
            json!({"issue_id":ID}),
        ),
        (
            "edit_issue_title",
            edit.clone(),
            "PATCH",
            format!("{ROOT}/13"),
            json!({"task":title,"base_version":4}),
            json!({"updated":true}),
        ),
        (
            "edit_issue",
            combined.clone(),
            "PATCH",
            format!("{ROOT}/13"),
            json!({"task":title,"description":description,"base_version":4}),
            json!({"updated":true}),
        ),
        (
            "edit_issue",
            json!({"project":"ops","issue":"13","description":"updated"}),
            "PATCH",
            format!("{ROOT}/13"),
            json!({"description":"updated"}),
            json!({"updated":true}),
        ),
        (
            "edit_issue",
            json!({"project":"ops","issue":"13","description":""}),
            "PATCH",
            format!("{ROOT}/13"),
            json!({"description":""}),
            json!({"updated":true}),
        ),
        (
            "change_issue_label",
            label.clone(),
            "PATCH",
            format!("{ROOT}/{ID}/labels"),
            json!({"base_version":5,"label":"Égalité","operation":"remove"}),
            json!({"version":5,"changed":false}),
        ),
    ] {
        let n = seen.lock().unwrap().len();
        let (status, res) = run(name, args).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(res["result"]["isError"], false);
        assert_eq!(res["result"]["structuredContent"], receipt);
        assert!(!res.to_string().contains("private"));
        let hits = seen.lock().unwrap();
        assert_eq!(hits.len(), n + 1);
        assert_eq!(hits[n], (method.to_owned(), path, wire));
    }
    let n = seen.lock().unwrap().len();
    let missing = json!({"project":"ops","issue":"13"});
    for (name, args) in [
        ("edit_issue", missing.clone()),
        ("edit_issue_title", missing.clone()),
        (
            "edit_issue_title",
            json!({"project":"ops","issue":"13","title":"x","description":"unexpected"}),
        ),
    ] {
        let (_, result) = run(name, args).await;
        assert_eq!(result["result"]["isError"], true);
        assert_eq!(seen.lock().unwrap().len(), n);
    }
    for (name, args, key, value) in [
        ("create_issue", &create, "project", json!("work/ops")),
        ("create_issue", &create, "title", json!(" ")),
        ("create_issue", &create, "title", json!("é".repeat(4097))),
        (
            "create_issue",
            &create,
            "description",
            json!("é".repeat(4097)),
        ),
        ("create_issue", &create, "request_id", json!("bad")),
        ("create_issue", &create, "blocked_by", json!(["13"])),
        ("create_issue", &create, "workflow_id", json!("not-a-uuid")),
        ("edit_issue_title", &edit, "issue", json!("../13")),
        ("edit_issue_title", &edit, "title", json!(" ")),
        ("edit_issue_title", &edit, "base_version", json!(0)),
        ("change_issue_label", &label, "operation", json!("replace")),
        ("change_issue_label", &label, "label", json!("A\nB")),
        ("change_issue_label", &label, "label", json!(" A")),
        ("change_issue_label", &label, "label", json!("é".repeat(33))),
        ("change_issue_label", &label, "base_version", json!(0)),
        ("change_issue_label", &label, "instance", json!("other")),
    ] {
        let mut args = args.clone();
        args[key] = value;
        let n = seen.lock().unwrap().len();
        let (s, r) = run(name, args).await;
        assert!(r["result"]["isError"] == true || s == StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(seen.lock().unwrap().len(), n);
    }

    for (name, args, key, value, guidance) in [
        (
            "create_issue",
            &create,
            "title",
            json!("conflict"),
            "HTTP 409",
        ),
        (
            "create_issue",
            &create,
            "title",
            json!("malformed"),
            "original project",
        ),
        (
            "edit_issue_title",
            &edit,
            "base_version",
            json!(1),
            "Inspect the current issue",
        ),
        (
            "edit_issue",
            &combined,
            "base_version",
            json!(7),
            "outcome unknown",
        ),
        (
            "change_issue_label",
            &label,
            "base_version",
            json!(1),
            "Inspect the current issue",
        ),
        (
            "change_issue_label",
            &label,
            "base_version",
            json!(6),
            "HTTP 403",
        ),
    ] {
        let mut args = args.clone();
        args[key] = value;
        let n = seen.lock().unwrap().len();
        let (_, r) = run(name, args).await;
        assert_eq!(r["result"]["isError"], true);
        let msg = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains(guidance), "{msg}");
        assert!(!msg.contains("private"));
        assert_eq!(seen.lock().unwrap().len(), n + 1);
    }
    task.abort();
}
