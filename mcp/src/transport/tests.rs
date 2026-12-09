use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use tower::ServiceExt;

#[derive(Debug)]
struct Observation {
    method: String,
    path: String,
    query: String,
    body: Value,
    authorized: bool,
}
async fn frame(
    app: &Router,
    method: &str,
    params: Value,
    id: bool,
    host: &str,
    origin: Option<&str>,
) -> (StatusCode, Value) {
    let mut obj = json!({"jsonrpc":"2.0","method":method,"params":params});
    if id {
        obj["id"] = json!(7);
    }
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", host)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json");
    if let Some(s) = origin {
        req = req.header("origin", s);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::from(obj.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let b = to_bytes(response.into_body(), 65536).await.unwrap();
    (status, serde_json::from_slice(&b).unwrap_or(Value::Null))
}
#[tokio::test]
async fn only_valid_tool_calls_use_the_fixed_upstream_once_each() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let captures = hits.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let captures = captures.clone();
        async move {
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, 32768).await.unwrap();
            let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let observation = Observation {
                method: parts.method.to_string(),
                path: parts.uri.path().to_owned(),
                query: parts.uri.query().unwrap_or("").into(),
                body,
                authorized: parts.headers.get("authorization").unwrap() == "Bearer sk-she-for-test",
            };
            let conflict = observation.method == "POST";
            captures.lock().unwrap().push(observation);
            if conflict {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"message":"sensitive upstream text"})),
                )
            } else {
                (StatusCode::OK, Json(json!({"sample":true})))
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let api = Api::new(
        &format!("http://{address}"),
        "work",
        "sk-she-for-test".into(),
    )
    .unwrap();
    let events = Events::open(
        &temp.path().join("events.sqlite"),
        "https://callback.example",
        api.clone(),
    )
    .unwrap();
    let authority = "127.0.0.1:8432";
    let app = router(authority.parse().unwrap(), api, Arc::new(events));
    let run = |name: &'static str, args: Value| {
        frame(
            &app,
            "tools/call",
            json!({"name":name,"arguments":args}),
            true,
            authority,
            None,
        )
    };
    let write = json!({"project":"ops","issue":"23","base_version":12,"request_id":"7f5cb82f-6f4e-4261-a5f5-30ee060241a2","body":"test note"});
    let call = json!({"name":"append_issue_comment","arguments":write});
    assert_eq!(
        frame(
            &app,
            "tools/call",
            call.clone(),
            true,
            "untrusted.example",
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        frame(
            &app,
            "tools/call",
            call.clone(),
            true,
            authority,
            Some("https://elsewhere.example")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        frame(&app, "tools/call", call, false, authority, None)
            .await
            .0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        frame(&app, "events/subscribe", json!({}), false, authority, None)
            .await
            .0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        run("show_issue", json!({"project":"work/ops","issue":"1"}))
            .await
            .1["result"]["isError"],
        true
    );
    assert_eq!(
        run("list_issues", json!({"project":"ops","instance":"other"}))
            .await
            .1["result"]["isError"],
        true
    );
    assert_eq!(
        run("show_issue", json!({"project":"auto","issue":"3"}))
            .await
            .1["result"]["isError"],
        true
    );
    assert_eq!(hits.lock().unwrap().len(), 0);
    assert_eq!(
        run("show_issue", json!({"project":"ops","issue":"23"}))
            .await
            .1["result"]["structuredContent"]["sample"],
        true
    );
    assert_eq!(
        run(
            "list_issues",
            json!({"project":"ops","limit":2,"cursor":"c 1"})
        )
        .await
        .1["result"]["isError"],
        false
    );
    let conflict = run("append_issue_comment", write.clone()).await.1;
    assert_eq!(conflict["result"]["isError"], true);
    let message = conflict["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("HTTP 409")
            && message.contains("original request ID")
            && !message.contains("sensitive upstream text")
    );
    let h = hits.lock().unwrap();
    assert_eq!(h.len(), 3);
    assert!(h.iter().all(|hit| hit.authorized));
    assert_eq!(
        (&*h[0].method, &*h[0].path),
        ("GET", "/instances/work/v1/projects/ops/issues/23")
    );
    assert_eq!(
        (&*h[1].path, &*h[1].query),
        (
            "/instances/work/v1/projects/ops/issues",
            "limit=2&cursor=c+1"
        )
    );
    assert_eq!(
        (&*h[2].method, &*h[2].path),
        ("POST", "/instances/work/v1/projects/ops/issues/23/comments")
    );
    assert_eq!(
        h[2].body,
        json!({"request_id":write["request_id"],"base_version":12,"body":"test note"})
    );
    task.abort();
}
