use super::*;

#[tokio::test]
async fn known_issue_lifecycle_makes_one_fenced_request_or_none() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let captures = hits.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let captures = captures.clone();
        async move {
            let (p, body) = req.into_parts();
            assert_eq!(p.headers["authorization"], "Bearer sk-she-for-test");
            let bytes = to_bytes(body, 2048).await.unwrap();
            let json = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            let path = p.uri.to_string();
            captures
                .lock()
                .unwrap()
                .push((p.method.to_string(), path.clone(), json));
            if path.contains("/issues/8/") {
                (StatusCode::CONFLICT, "private peer").into_response()
            } else if path.contains("/issues/9/") {
                (StatusCode::OK, "private body").into_response()
            } else {
                StatusCode::NO_CONTENT.into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let api = Api::new(&format!("http://{addr}"), "work", "sk-she-for-test".into()).unwrap();
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let events = Events::open(
        &d.path().join("events.sqlite"),
        "https://receiver.example",
        api.clone(),
    )
    .unwrap();
    let host = "127.0.0.1:8432";
    let app = router(host.parse().unwrap(), api, Arc::new(events));
    let run = |name, args| {
        frame(
            &app,
            "tools/call",
            json!({"name":name,"arguments":args}),
            true,
            host,
            None,
        )
    };
    let args = |issue, version| json!({"project":"ops","issue":issue,"base_version":version});
    for (tool, action, decision) in [
        ("park_issue", "park", None),
        ("resume_issue", "resume", None),
        ("review_issue_proposal", "review", Some("approve")),
        ("review_issue_proposal", "review", Some("reject")),
    ] {
        let mut input = args("3", 7);
        let mut expected = json!({"base_version":7});
        if let Some(decision) = decision {
            input["decision"] = json!(decision);
            expected["decision"] = json!(decision);
        }
        let n = hits.lock().unwrap().len();
        let r = run(tool, input).await.1;
        assert_eq!(
            r["result"]["structuredContent"],
            json!({"acknowledged":true}),
            "{r}"
        );
        let got = hits.lock().unwrap();
        assert_eq!(got.len(), n + 1);
        assert_eq!(
            got[n],
            (
                "POST".into(),
                format!("/instances/work/v1/projects/ops/issues/3/{action}"),
                expected
            )
        );
    }
    let mut other = args("1", 1);
    other["project"] = json!("other/ops");
    let mut extra = args("1", 1);
    extra["request_id"] = json!("invented");
    let mut wrong = args("1", 1);
    wrong["decision"] = json!("list");
    for (tool, input) in [
        ("park_issue", other),
        ("park_issue", extra),
        ("resume_issue", args("ops/1", 1)),
        ("park_issue", args("1", 0)),
        ("review_issue_proposal", args("1", 1)),
        ("review_issue_proposal", wrong),
    ] {
        assert_eq!(run(tool, input).await.1["result"]["isError"], true);
    }
    assert_eq!(hits.lock().unwrap().len(), 4);
    for (id, msg) in [("8", "HTTP 409"), ("9", "outcome unknown")] {
        let r = run("resume_issue", args(id, 2)).await.1;
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(msg)
        );
        assert!(!r.to_string().contains("private"));
    }
    assert_eq!(hits.lock().unwrap().len(), 6);
    let state = "7bedeb75-d535-4007-bc72-ff48885f891a";
    let workflow = "b5a97713-9343-4653-bbc2-d5166b3f33b6";
    let move_input = |id| json!({"project":"ops","issue":id,"state":state,"base_version":7});
    for workflow in [None, Some(workflow)] {
        let mut input = move_input("3");
        let mut expected = json!({"state":state,"base_version":7});
        if let Some(workflow) = workflow {
            input["workflow_id"] = json!(workflow);
            expected["workflow_id"] = json!(workflow);
        }
        let n = hits.lock().unwrap().len();
        let r = run("direct_move_issue", input).await.1;
        assert_eq!(
            r["result"]["structuredContent"],
            json!({"acknowledged":true}),
            "{r}"
        );
        let got = hits.lock().unwrap();
        assert_eq!(got.len(), n + 1);
        assert_eq!(
            got[n],
            (
                "POST".into(),
                "/instances/work/v1/projects/ops/issues/3/move".into(),
                expected
            )
        );
    }
    for (key, value) in [
        ("state", json!("Ready")),
        ("workflow_id", json!("default")),
        ("state", json!("00000000-0000-0000-0000-000000000000")),
        ("workflow_id", json!("00000000-0000-0000-0000-000000000000")),
        ("base_version", json!(0)),
        ("workflow_revision", json!(1)),
        ("issue", json!("other/3")),
    ] {
        let mut input = move_input("3");
        input[key] = value;
        assert_eq!(
            run("direct_move_issue", input).await.1["result"]["isError"],
            true
        );
    }
    assert_eq!(hits.lock().unwrap().len(), 8);
    for (id, msg) in [("8", "HTTP 409"), ("9", "outcome unknown")] {
        let r = run("direct_move_issue", move_input(id)).await.1;
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(msg),
            "{r}"
        );
        assert!(!r.to_string().contains("private"), "{r}");
    }
    assert_eq!(hits.lock().unwrap().len(), 10);
    task.abort();
}
