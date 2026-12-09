use super::*;

const ITEM: &str = "309aeaf7-fba8-4d6f-b06b-b0fb53bbb52d";
const PROJECT: &str = "/instances/work/v1/projects/ops/context/items";
const SHARED: &str = "/instances/work/v1/context/shared/items";

#[tokio::test]
async fn context_and_journal_reads_keep_scope_and_make_one_request() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let captures = hits.clone();
    let journal = format!("/instances/work/v1/projects/ops/states/{ITEM}/journal");
    let path = journal.clone();
    let app = Router::new().fallback(move |req: Request<Body>| {
        assert_eq!(req.method(), axum::http::Method::GET);
        assert_eq!(req.headers()["authorization"], "Bearer sk-she-for-test");
        let p = req.uri().path().to_owned();
        let q = req.uri().query().unwrap_or("").to_owned();
        let mut local = json!({
            "item_id":ITEM,"kind":"skill","scope":{"scope":"project_state","project_id":"ops","state_id":ITEM,"extra":"private"},
            "position":1,"name":"notes","revision":2,"activity_sequence":3,"extra":"private"
        });
        let mut shared = json!({
            "item_id":ITEM,"kind":"env","scope":{"scope":"global_state","state_id":ITEM},
            "position":1,"name":"LANG","revision":2,"activity_sequence":3
        });
        let version = json!({
            "version":1,"activity_sequence":5,"operation":"append","actor":"member",
            "request_id":ITEM,"base_version":null,"raw":"private"
        });
        let reply = if p == PROJECT {
            local["deleted"] = json!(true);
            json!({"items":[local],"next_cursor":"ops:7:next","raw":"private"})
        } else if p == format!("{PROJECT}/{ITEM}") {
            local["payload"] = json!({"kind":"skill","files":[
                {"path":"SKILL.md","content":"tool data","runner":"private"}
            ]});
            local
        } else if p == SHARED {
            shared["deleted"] = json!(false);
            json!({"items":[shared],"next_cursor":null})
        } else if p == format!("{SHARED}/{ITEM}") {
            shared["payload"] = json!({"kind":"env","value":"en_AU.UTF-8","extra":"private"});
            shared
        } else if p == path {
            let mut result = if q.is_empty() {
                json!({"version":0,"activity_sequence":null})
            } else {
                version.clone()
            };
            result["project_id"] = json!("ops");
            result["state_id"] = json!(ITEM);
            result["body"] = json!("stored content");
            if !q.is_empty() {
                result["appended_entry"] = json!("stored content");
            }
            result
        } else if p == format!("{path}/versions") {
            json!({"project_id":"ops","state_id":ITEM,"through_version":1,
                "versions":[version],"next_cursor":"ops:state:1:5"})
        } else {
            panic!("unexpected GET {p}")
        };
        captures.lock().unwrap().push((p,q));
        async move { Json(reply) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = Api::new(
        &format!("http://{address}"),
        "work",
        "sk-she-for-test".into(),
    )
    .unwrap();
    for (name, args, pointer, expected) in [
        (
            "list_project_context",
            json!({"project":"ops","cursor":"ops:6:prev"}),
            "/items/0/deleted",
            json!(true),
        ),
        (
            "show_project_context",
            json!({"project":"ops","item":ITEM,"revision":2}),
            "/payload/files/0/content",
            json!("tool data"),
        ),
        (
            "list_shared_context",
            json!({}),
            "/items/0/scope/scope",
            json!("global_state"),
        ),
        (
            "show_shared_context",
            json!({"item":ITEM}),
            "/payload/value",
            json!("en_AU.UTF-8"),
        ),
        (
            "show_journal",
            json!({"project":"ops","state":ITEM}),
            "/version",
            json!(0),
        ),
        (
            "show_journal",
            json!({"project":"ops","state":ITEM,"version":1}),
            "/appended_entry",
            json!("stored content"),
        ),
        (
            "list_journal_versions",
            json!({"project":"ops","state":ITEM,"cursor":"ops:state:prev"}),
            "/versions/0/actor",
            json!("member"),
        ),
    ] {
        let reply = api.call(name, args).await.unwrap();
        assert_eq!(reply.pointer(pointer), Some(&expected), "{reply}");
        assert!(!reply.to_string().contains("private"), "{reply}");
    }
    for (name, args) in [
        ("list_project_context", json!({"project":"work/ops"})),
        ("list_shared_context", json!({"project":"ops"})),
        ("list_shared_context", json!({"cursor":"\n"})),
        (
            "show_project_context",
            json!({"project":"ops","item":ITEM,"revision":0}),
        ),
        ("show_shared_context", json!({"item":"../items"})),
        ("show_journal", json!({"project":"ops","state":"Implement"})),
        (
            "show_journal",
            json!({"project":"ops","state":ITEM,"version":-1}),
        ),
        (
            "list_journal_versions",
            json!({"project":"ops","state":ITEM,"cursor":"a".repeat(4097)}),
        ),
    ] {
        assert!(api.call(name, args).await.is_err(), "{name}");
    }
    assert_eq!(
        *hits.lock().unwrap(),
        [
            (PROJECT.to_owned(), "cursor=ops%3A6%3Aprev".to_owned()),
            (format!("{PROJECT}/{ITEM}"), "revision=2".to_owned()),
            (SHARED.to_owned(), String::new()),
            (format!("{SHARED}/{ITEM}"), String::new()),
            (journal.clone(), String::new()),
            (journal.clone(), "version=1".to_owned()),
            (
                format!("{journal}/versions"),
                "cursor=ops%3Astate%3Aprev".to_owned()
            ),
        ]
    );
    task.abort();
}

#[tokio::test]
async fn journal_writes_preserve_scope_receipts_and_exact_retry_arguments() {
    use shunt_api::journals::{JOURNAL_BODY_LIMIT, JOURNAL_ENTRY_LIMIT};
    const REQUEST: &str = "104f7c5c-1cc7-4b00-b2f1-807a356afd9b";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hits = seen.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let hits = hits.clone();
        async move {
            let (parts, body) = req.into_parts();
            assert_eq!(parts.headers["authorization"], "Bearer sk-she-test");
            assert_eq!(parts.uri.to_string(), format!("/instances/work/v1/projects/ops/states/{ITEM}/journal"));
            let args: Value = serde_json::from_slice(&to_bytes(body,512*1024).await.unwrap()).unwrap();
            let mut seen = hits.lock().unwrap();
            seen.push((parts.method.to_string(), args.clone()));
            if seen.len() == 1 {
                // The write can have committed even if its receipt is unreadable.
                return "private upstream text".into_response();
            }
            if args["base_version"] == 42 {
                return (StatusCode::CONFLICT,"private upstream text").into_response();
            }
            if args["entry"] == "forbidden" {
                return (StatusCode::FORBIDDEN,"private upstream text").into_response();
            }
            Json(json!({"project_id":"ops","state_id":ITEM,"version":1,
                "activity_sequence":7,"request_id":args["request_id"],"raw":"private upstream text"})).into_response()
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
    for (name, destructive) in [("append_journal", false), ("replace_journal", true)] {
        let t = catalog["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap();
        assert_eq!(t["annotations"]["readOnlyHint"], false);
        assert_eq!(t["annotations"]["destructiveHint"], destructive);
        assert_eq!(t["annotations"]["idempotentHint"], false);
    }
    let append =
        |entry: &str| json!({"project":"ops","state":ITEM,"request_id":REQUEST,"entry":entry});
    let replace = |version: i64, body: &str| json!({"project":"ops","state":ITEM,"request_id":REQUEST,"base_version":version,"body":body});
    // Unique IDs for distinct intended operations; only exact retry shares the ID.
    let large_entry = "\u{1}".repeat(JOURNAL_ENTRY_LIMIT);
    let args = append(&large_entry);
    let unknown = run("append_journal", args.clone()).await.1;
    assert_eq!(unknown["result"]["isError"], true);
    assert!(unknown.to_string().contains("outcome unknown"));
    assert!(!unknown.to_string().contains("private"));
    assert_eq!(seen.lock().unwrap().len(), 1);
    let reply = run("append_journal", args).await.1;
    assert_eq!(
        reply["result"]["structuredContent"],
        json!({"project_id":"ops","state_id":ITEM,"version":1,"activity_sequence":7,"request_id":REQUEST})
    );
    assert!(!reply.to_string().contains("private"));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0],
            (
                "POST".into(),
                json!({"request_id":REQUEST,"entry":large_entry})
            )
        );
        assert_eq!(seen[1], seen[0]);
    }
    for (i, (version, body)) in [
        (0, "\u{1}".repeat(JOURNAL_BODY_LIMIT)),
        (1, String::new()),
        (42, "stale".into()),
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = replace(version, &body);
        let id = uuid::Uuid::from_u128(100 + i as u128);
        args["request_id"] = json!(id);
        let (status, reply) = run("replace_journal", args).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["result"]["isError"], version == 42);
        assert!(!reply.to_string().contains("private"));
        assert_eq!(
            seen.lock().unwrap()[2 + i],
            (
                "PUT".into(),
                json!({"request_id":id,"base_version":version,"body":body})
            )
        );
    }
    let mut args = append("forbidden");
    args["request_id"] = json!(uuid::Uuid::from_u128(500));
    let denied = run("append_journal", args).await.1;
    assert!(denied.to_string().contains("403"));
    assert!(!denied.to_string().contains("private"));
    let mut scoped = append("e");
    scoped["instance"] = json!("other");
    let mut bad_id = append("e");
    bad_id["request_id"] = json!(uuid::Uuid::nil());
    let mut bad_project = append("e");
    bad_project["project"] = json!("work/other");
    let mut bad_state = replace(1, "");
    bad_state["state"] = json!("../states");
    for (name, args) in [
        ("append_journal", scoped),
        ("append_journal", bad_id),
        ("append_journal", bad_project),
        ("replace_journal", bad_state),
        ("append_journal", append(" \n")),
        ("append_journal", append("x\0")),
        (
            "append_journal",
            append(&"é".repeat(JOURNAL_ENTRY_LIMIT / 2 + 1)),
        ),
        ("replace_journal", replace(0, "")),
        ("replace_journal", replace(-1, "x")),
        ("replace_journal", replace(1, " \n")),
        ("replace_journal", replace(1, "x\0")),
        (
            "replace_journal",
            replace(1, &"é".repeat(JOURNAL_BODY_LIMIT / 2 + 1)),
        ),
    ] {
        assert_eq!(run(name, args).await.1["result"]["isError"], true, "{name}");
    }
    for (name, limit) in [
        ("show_journal", 32 * 1024),
        ("append_journal", JOURNAL_ENTRY_LIMIT * 6 + 1024),
        ("replace_journal", JOURNAL_BODY_LIMIT * 6 + 1024),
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
    assert_eq!(seen.lock().unwrap().len(), 6);
    task.abort();
}
