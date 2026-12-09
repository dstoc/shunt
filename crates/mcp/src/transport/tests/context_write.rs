use super::*;

#[tokio::test]
async fn context_writes_use_one_qualified_request_and_preserve_revision_guards() {
    const ITEM: &str = "1f3ee664-4024-4340-9660-778dd7e429ba";
    const STATE: &str = "4bd5bc21-7d6d-482b-b147-1b3cca591d45";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hits = seen.clone();
    let upstream=Router::new().fallback(move |req: Request<Body>| {
        let hits=hits.clone();
        async move {
            let (parts,body)=req.into_parts();
            assert_eq!(parts.headers["authorization"],"Bearer sk-she-test");
            assert_eq!(parts.uri.path(), format!("/instances/work/v1/projects/ops/context/items/{ITEM}"));
            let text=to_bytes(body,shunt_api::context::PUT_LIMIT).await.unwrap();
            let body=serde_json::from_slice::<Value>(&text).unwrap_or(Value::Null);
            let deleted=parts.method == "DELETE";
            hits.lock().unwrap().push((parts.method.to_string(),parts.uri.query().map(str::to_owned),body.clone()));
            if body["base_revision"] == 13 {
                return (StatusCode::CONFLICT,"private upstream").into_response();
            }
            if body["base_revision"] == 14 {
                return "private upstream".into_response();
            }
            let it=&body["item"];
            let receipt=if deleted {
                assert_eq!(parts.uri.query(),Some("base_revision=2"));
                json!({"kind":"prompt","scope":{"scope":"project","project_id":"ops"},"position":9,"name":"guidance","revision":3})
            } else {
                json!({"kind":it["payload"]["kind"],"scope":it["scope"],"position":it["position"],"name":it["name"],"revision":body["base_revision"].as_i64().unwrap()+1})
            };
            let mut receipt=receipt;
            if body["base_revision"] == 15 {
                receipt["scope"] = json!({"scope":"global"});
            }
            receipt["item_id"]=json!(ITEM);
            receipt["activity_sequence"]=json!(8);
            receipt["deleted"]=json!(deleted);
            receipt["payload"]=json!({"secret":"private upstream"});
            Json(receipt).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let api = Api::new(&format!("http://{addr}"), "work", "sk-she-test".into()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let events = Events::open(
        &dir.path().join("events.sqlite"),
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
    let catalog = frame(&app, "tools/list", json!({}), true, host, None)
        .await
        .1;
    for name in [
        "create_project_context",
        "replace_project_context",
        "delete_project_context",
    ] {
        let t = catalog["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap();
        assert_eq!(t["annotations"]["readOnlyHint"], false);
        assert_eq!(
            t["annotations"]["destructiveHint"],
            name != "create_project_context"
        );
        assert_eq!(t["annotations"]["idempotentHint"], false);
    }
    let save = |payload| json!({"project":"ops","item":ITEM,"position":9,"name":"guidance","payload":payload});
    let prompt = save(json!({"kind":"prompt","body":"new guidance","required":true}));
    let mut env = save(json!({"kind":"env","value":"en_AU.UTF-8"}));
    env["name"] = json!("LANG");
    let mut skill = save(
        json!({"kind":"skill","files":[{"path":"SKILL.md","content":"\u{1}".repeat(65536)},{"path":"notes.md","content":"\u{1}".repeat(65536-16)}]}),
    );
    skill["state"] = json!(STATE);
    skill["base_revision"] = json!(1);
    for (name, args) in [
        ("create_project_context", prompt.clone()),
        ("replace_project_context", skill.clone()),
        (
            "create_project_context",
            save(
                json!({"kind":"repository","source":"https://example.test/repo","checkout_dir":"repo"}),
            ),
        ),
        ("create_project_context", env),
        (
            "delete_project_context",
            json!({"project":"ops","item":ITEM,"base_revision":2}),
        ),
    ] {
        let n = seen.lock().unwrap().len();
        let (status, response) = run(name, args).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert!(
            response["result"]["structuredContent"]
                .get("payload")
                .is_none()
        );
        assert_eq!(seen.lock().unwrap().len(), n + 1);
    }
    {
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0].2,
            json!({"base_revision":0,"item":{"scope":{"scope":"project","project_id":"ops"},"position":9,"name":"guidance","payload":prompt["payload"]}})
        );
        assert_eq!(
            seen[1].2,
            json!({"base_revision":1,"item":{"scope":{"scope":"project_state","project_id":"ops","state_id":STATE},"position":9,"name":"guidance","payload":skill["payload"]}})
        );
        assert_eq!(
            seen[4],
            ("DELETE".into(), Some("base_revision=2".into()), Value::Null)
        );
    }
    for (version, msg) in [
        (13, "HTTP 409"),
        (14, "outcome unknown"),
        (15, "outcome unknown"),
    ] {
        let mut args = prompt.clone();
        args["base_revision"] = json!(version);
        let r = run("replace_project_context", args).await.1;
        assert_eq!(r["result"]["isError"], true);
        assert!(r.to_string().contains(msg));
        assert!(!r.to_string().contains("private upstream"));
    }
    for (field, value) in [
        ("scope", json!({"scope":"global"})),
        ("project", json!("other/ops")),
        ("item", json!("../items")),
        ("state", json!("Implement")),
        ("base_revision", Value::Null),
        (
            "payload",
            json!({"kind":"prompt","body":"x","required":true,"secret":"never"}),
        ),
        (
            "payload",
            json!({"kind":"skill","files":[{"path":"x","content":"é".repeat(32769)}]}),
        ),
    ] {
        let mut args = prompt.clone();
        args[field] = value;
        assert_eq!(
            run("create_project_context", args).await.1["result"]["isError"],
            true,
            "{field}"
        );
    }
    assert_eq!(
        run("replace_project_context", prompt).await.1["result"]["isError"],
        true
    );
    assert_eq!(
        run(
            "delete_project_context",
            json!({"project":"ops","item":ITEM,"base_revision":0})
        )
        .await
        .1["result"]["isError"],
        true
    );
    for (name, limit) in [
        ("create_project_context", api::knowledge::MAX_CONTEXT_FRAME),
        ("delete_project_context", 32 * 1024),
        ("list_project_context", 32 * 1024),
    ] {
        let mut b=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":{}}})).unwrap();
        b.resize(limit + 1, b' ');
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("host", host)
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(Body::from(b))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
    assert_eq!(seen.lock().unwrap().len(), 8);
    task.abort();
}
