use super::*;

#[tokio::test]
async fn relation_calls_use_only_the_explicit_qualified_operands() {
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
            if path.ends_with("/8/duplicate") {
                (StatusCode::CONFLICT, "private peer").into_response()
            } else if path.ends_with("/9/duplicate") {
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
    let blocker = "change_issue_blocker";
    let duplicate = "change_issue_duplicate";
    let edge = |op| json!({"dependent_project":"ops","dependent":"3","prerequisite_project":"queue","prerequisite":"5","operation":op});
    let alias = |issue, edit| json!({"project":"ops","alias":issue,"edit":edit});
    let edge_path =
        "/instances/work/v1/issues/3/blockers/5?dependent_project=ops&prerequisite_project=queue";
    for (name, args, method, path, expected) in [
        (
            "change_issue_parent",
            json!({"project":"ops","child":"3","edit":{"action":"add","target":"5"}}),
            "POST",
            "/instances/work/v1/projects/ops/issues/3/parent",
            json!({"action":"add","target":"5"}),
        ),
        (blocker, edge("add"), "PUT", edge_path, Value::Null),
        (blocker, edge("remove"), "DELETE", edge_path, Value::Null),
        (
            duplicate,
            alias("3", json!({"action":"add","target":"5"})),
            "POST",
            "/instances/work/v1/projects/ops/issues/3/duplicate",
            json!({"action":"add","target":"5"}),
        ),
        (
            duplicate,
            alias("3", json!({"action":"move","from":"5","to":"6"})),
            "POST",
            "/instances/work/v1/projects/ops/issues/3/duplicate",
            json!({"action":"move","from":"5","to":"6"}),
        ),
        (
            duplicate,
            alias("3", json!({"action":"remove","target":"6"})),
            "POST",
            "/instances/work/v1/projects/ops/issues/3/duplicate",
            json!({"action":"remove","target":"6"}),
        ),
    ] {
        let n = hits.lock().unwrap().len();
        let r = run(name, args).await.1;
        assert_eq!(
            r["result"]["structuredContent"],
            json!({"acknowledged":true}),
            "{r}"
        );
        let got = hits.lock().unwrap();
        assert_eq!(got.len(), n + 1);
        assert_eq!(got[n], (method.into(), path.into(), expected));
    }
    let mut unqualified = edge("add");
    unqualified
        .as_object_mut()
        .unwrap()
        .remove("prerequisite_project");
    let mut cross_instance = edge("remove");
    cross_instance["dependent_project"] = json!("another/ops");
    let mut extra = edge("add");
    extra["request_id"] = json!("invented");
    for (name, args) in [
        (blocker, unqualified),
        (blocker, cross_instance),
        (blocker, extra),
        (
            duplicate,
            alias("3", json!({"action":"add","target":"ops/5"})),
        ),
        (
            duplicate,
            alias("3", json!({"action":"remove","target":"5","from":"6"})),
        ),
        (duplicate, alias("3", json!({"action":"move","from":"5"}))),
        (
            duplicate,
            alias("3", json!({"action":"move","from":"5","to":"../"})),
        ),
    ] {
        assert_eq!(run(name, args).await.1["result"]["isError"], true);
    }
    assert_eq!(hits.lock().unwrap().len(), 6);
    for (issue, message) in [("8", "HTTP 409"), ("9", "outcome unknown")] {
        let r = run(
            duplicate,
            alias(issue, json!({"action":"add","target":"5"})),
        )
        .await
        .1;
        assert_eq!(r["result"]["isError"], true);
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(message)
        );
        assert!(!r.to_string().contains("private"));
    }
    assert_eq!(hits.lock().unwrap().len(), 8);
    task.abort();
}
