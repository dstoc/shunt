use super::*;
use uuid::Uuid;

#[tokio::test]
async fn configuration_calls_are_qualified_once_and_reject_invalid_input_locally() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let id = Uuid::from_u128(1);
    let state = Uuid::from_u128(2);
    let doc = json!({"id":id,"name":"Flow","revision":3,"initial_state_id":state,"states":[{"id":state,"name":"Build","position":0,"category":"active"}],"transitions":[]});
    let pol = json!({"revision":3,"source":"test"});
    let hits = seen.clone();
    let view = doc.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let hits = hits.clone();
        let view = view.clone();
        let pol = pol.clone();
        async move {
            let (parts, body) = req.into_parts();
            let method = parts.method.to_string();
            assert_eq!(parts.headers["authorization"], "Bearer sk-she-test");
            let path = parts.uri.path().to_string();
            let bytes = to_bytes(body, 128 * 1024).await.unwrap();
            let value = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
            hits.lock()
                .unwrap()
                .push((method.clone(), parts.uri.to_string(), value.clone()));
            let result = match (method.as_str(), path.as_str()) {
                ("GET", "/instances/work/v1/workflows") => json!({"items":[],"next_after":null}),
                ("GET" | "PUT", "/instances/work/v1/policy") => pol,
                ("DELETE", _) => return StatusCode::NO_CONTENT.into_response(),
                _ => view,
            };
            Json(result).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let api = Api::new(&format!("http://{addr}"), "work", "sk-she-test".into()).unwrap();
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let events = Events::open(
        &temp.path().join("events.sqlite"),
        "https://callback.example",
        api.clone(),
    )
    .unwrap();
    let host = "127.0.0.1:8432";
    let app = router(host.parse().unwrap(), api, Arc::new(events));
    let run = |name: &'static str, args: Value| {
        frame(
            &app,
            "tools/call",
            json!({"name":name,"arguments":args}),
            true,
            host,
            None,
        )
    };
    let mut new = doc.clone();
    new.as_object_mut().unwrap().remove("revision");
    let save = json!({"source":"test","base_revision":3});
    let catalog = frame(&app, "tools/list", json!({}), true, host, None)
        .await
        .1;
    let advertised = catalog["result"]["tools"].as_array().unwrap();
    for (name, args, method, path) in [
        (
            "list_workflows",
            json!({"after":id}),
            "GET",
            format!("workflows?after={id}"),
        ),
        (
            "show_workflow",
            json!({"workflow_id":id,"revision":3}),
            "GET",
            format!("workflows/{id}?revision=3"),
        ),
        (
            "create_workflow",
            json!({"definition":new}),
            "POST",
            "workflows".into(),
        ),
        (
            "replace_workflow",
            json!({"definition":doc}),
            "PUT",
            format!("workflows/{id}"),
        ),
        (
            "retire_workflow",
            json!({"workflow_id":id,"base_revision":3}),
            "DELETE",
            format!("workflows/{id}?base_revision=3"),
        ),
        ("show_routing_policy", json!({}), "GET", "policy".into()),
        (
            "replace_routing_policy",
            save.clone(),
            "PUT",
            "policy".into(),
        ),
    ] {
        let entry = advertised
            .iter()
            .find(|t| t["name"] == name)
            .expect("config tool advertised");
        assert_eq!(entry["annotations"]["readOnlyHint"], method == "GET");
        assert_eq!(entry["inputSchema"]["additionalProperties"], false);
        let n = seen.lock().unwrap().len();
        let (_, result) = run(name, args).await;
        assert_eq!(result["result"]["isError"], false, "{name}: {result}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), n + 1);
        assert_eq!(seen[n].0, method);
        assert_eq!(seen[n].1, format!("/instances/work/v1/{path}"));
        match name {
            "create_workflow" => {
                let mut body = seen[n].2.clone();
                assert_eq!(
                    body.as_object_mut().unwrap().remove("revision"),
                    Some(json!(0))
                );
                assert_eq!(body, new);
            }
            "replace_workflow" => assert_eq!(seen[n].2, doc),
            "replace_routing_policy" => assert_eq!(seen[n].2, save),
            _ => assert!(seen[n].2.is_null()),
        }
    }
    let n = seen.lock().unwrap().len();
    for (name, args) in [
        ("show_workflow", json!({"workflow_id":"../policy"})),
        ("show_workflow", json!({"workflow_id":id,"revision":0})),
        ("list_workflows", json!({"instance":"other"})),
        ("replace_workflow", json!({"definition":new})),
        ("create_workflow", json!({"definition":doc})),
        (
            "replace_workflow",
            json!({"definition":{"id":id,"revision":3}}),
        ),
        (
            "retire_workflow",
            json!({"workflow_id":id,"base_revision":0}),
        ),
        ("show_routing_policy", json!({"project":"default"})),
        (
            "replace_routing_policy",
            json!({"source":"x","base_revision":0}),
        ),
        (
            "replace_routing_policy",
            json!({"source":"x".repeat(16385),"base_revision":1}),
        ),
    ] {
        assert_eq!(run(name, args).await.1["result"]["isError"], true, "{name}");
    }
    assert_eq!(seen.lock().unwrap().len(), n);
    // Compare exact raw envelope lengths, not JSON's post-decode character count.
    let padded = |name: &str, args: &Value, size: usize| {
        let mut b=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        assert!(b.len() <= size);
        b.resize(size, b' ');
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", host)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(Body::from(b))
            .unwrap()
    };
    for (name, args, limit) in [
        ("list_workflows", json!({}), 32 * 1024),
        (
            "replace_workflow",
            json!({"definition":doc}),
            api::config::large_frame_limit("replace_workflow").unwrap(),
        ),
        (
            "replace_routing_policy",
            json!({"source":"\u{0}".repeat(16384),"base_revision":1}),
            api::config::MAX_FRAME,
        ),
    ] {
        let n = seen.lock().unwrap().len();
        assert_eq!(
            app.clone()
                .oneshot(padded(name, &args, limit))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(padded(name, &args, limit + 1))
                .await
                .unwrap()
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(seen.lock().unwrap().len(), n + 1);
    }
    task.abort();
}
