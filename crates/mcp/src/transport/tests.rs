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
fn upstream_issue() -> Value {
    // Real integration detail with nullable fields and forward-compatible data.
    json!({
        "issue_id":"f25a732c-325f-4d03-b8f5-672647f7aac9", "project_id":"ops",
        "number":23, "title":"Example", "description":null, "version":12,
        "workflow_id":"work","workflow_name":"Development","effective_status":"quarantined", "workflow_revision":7, "workflow_state":null,
        "workflow_state_name":null, "workflow_state_kind":null, "state_entry_version":null,
        "proposal_status":null, "manually_parked":false, "labels":["example"],
        "duplicate_of":null, "blocked_by":[{"issue_id":"a","canonical_issue_id":"b","extra":true}],
        "blocked_by_truncated":true, "blocks":[], "blocks_truncated":false, "added_later":42
    })
}

fn upstream_page() -> Value {
    json!({"items":[{"issue_id":"f25a732c-325f-4d03-b8f5-672647f7aac9","number":23,
        "title":"Example","version":12,"workflow_name":"Development","workflow_id":"work","effective_status":"quarantined","workflow_state_name":null,"workflow_state_kind":null,"workflow_revision":7,"workflow_state":null,
        "added_later":"kept"}],"next_cursor":null})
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
            let collection = observation.path.ends_with("/issues");
            let read = match observation.path.as_str() {
                "/instances/work/v1/projects" => Some(json!({"items":[{"id":"ops","name":"Operations","default_workflow_id":"7f5cb82f-6f4e-4261-a5f5-30ee060241a2"}],"next_after":"ops"})),
                "/instances/work/v1/projects/ops/pickup" => Some(json!({"project_id":"ops","name":"Operations","default_workflow_id":"workflow","default_workflow_revision":1,"agent_pickup_supported":true,"paused":false,"revision":1,"archived":false,"archive_revision":1})),
                "/instances/work/v1/projects/ops/issues/23/comments" => Some(json!({"items":[{"issue_version":13,"revision":1,"timestamp":42,"body":"comment"}],"next_after":13})),
                "/instances/work/v1/projects/ops/issues/23/comments/13/history" => Some(json!({"items":[{"revision":2,"timestamp":43,"body":"updated comment"}],"next_after":2})),
                "/instances/work/v1/integration/projects/ops/issues/23/workflow" => Some(json!({
                    "issue_id":"f25a732c-325f-4d03-b8f5-672647f7aac9","version":12,
                    "workflow_revision":7,"available_actions":["complete"],
                    "pull_requests":[{"version_id":"7f5cb82f-6f4e-4261-a5f5-30ee060241a2","url":"https://example.test/pull/1"}]
                })),
                _ => None,
            };
            captures.lock().unwrap().push(observation);
            if conflict {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"message":"sensitive upstream text"})),
                )
            } else if let Some(read) = read {
                (StatusCode::OK, Json(read))
            } else if collection {
                (StatusCode::OK, Json(upstream_page()))
            } else {
                (StatusCode::OK, Json(upstream_issue()))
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
    let write = json!({"project":"ops","issue":"23","request_id":"7f5cb82f-6f4e-4261-a5f5-30ee060241a2","body":"test note"});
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
    for issue in [
        "ops/23",
        "f25a732c325f4d03b8f5672647f7aac9",
        "00000000000000000001",
    ] {
        assert_eq!(
            run("show_issue", json!({"project":"ops", "issue":issue}))
                .await
                .1["result"]["isError"],
            true
        );
    }
    for (k, v) in [
        ("blind", json!(true)),
        ("base_version", json!(0)),
        ("body", json!("é".repeat(2049))),
    ] {
        let mut invalid = write.clone();
        invalid[k] = v;
        assert_eq!(
            run("append_issue_comment", invalid).await.1["result"]["isError"],
            true
        );
    }
    for (tool, arguments) in [
        ("list_projects", json!({"after":"other/ops"})),
        ("show_project", json!({"project":"ops","instance":"other"})),
        (
            "list_issue_comments",
            json!({"project":"ops","issue":"23","after":-1}),
        ),
        (
            "list_comment_revisions",
            json!({"project":"ops","issue":"23","comment_version":0}),
        ),
    ] {
        assert_eq!(run(tool, arguments).await.1["result"]["isError"], true);
    }
    for (tool, arguments) in [
        ("list_routed_issues", json!({"project":"work/ops"})),
        (
            "list_routed_issue_actions",
            json!({"project":"ops","issue":"ops/23"}),
        ),
        (
            "take_routed_issue_action",
            json!({"project":"ops","issue":"23","action":"../complete","base_version":12,"workflow_revision":7}),
        ),
        (
            "take_routed_issue_action",
            json!({"project":"ops","issue":"23","action":"complete","base_version":12,"workflow_revision":0}),
        ),
    ] {
        assert_eq!(run(tool, arguments).await.1["result"]["isError"], true);
    }
    assert_eq!(hits.lock().unwrap().len(), 0);
    assert_eq!(
        run("show_issue", json!({"project":"ops","issue":"23"}))
            .await
            .1["result"]["structuredContent"],
        upstream_issue()
    );
    assert_eq!(
        run(
            "list_issues",
            json!({"project":"ops","limit":2,"cursor":"c 1","workflow_id":"00000000-0000-0000-0000-000000000012","state_id":"00000000-0000-0000-0000-000000000034","effective_status":"parked","include_duplicates":true,"include_terminal":true})
        )
        .await
        .1["result"]["structuredContent"],
        upstream_page()
    );
    let conflict = run("append_issue_comment", write.clone()).await.1;
    assert_eq!(conflict["result"]["isError"], true);
    let message = conflict["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        message.contains("HTTP 409")
            && message.contains("original request ID")
            && !message.contains("sensitive upstream text")
    );
    let upper_uuid = "F25A732C-325F-4D03-B8F5-672647F7AAC9";
    assert_eq!(
        run("show_issue", json!({"project":"ops","issue":upper_uuid}))
            .await
            .1["result"]["structuredContent"],
        upstream_issue()
    );
    let read_cases = [
        (
            "list_projects",
            json!({"after":"initial"}),
            "/instances/work/v1/projects",
            "after=initial",
            "ops",
        ),
        (
            "show_project",
            json!({"project":"ops"}),
            "/instances/work/v1/projects/ops/pickup",
            "",
            "ops",
        ),
        (
            "list_issue_comments",
            json!({"project":"ops","issue":"23","after":12}),
            "/instances/work/v1/projects/ops/issues/23/comments",
            "after=12",
            "comment",
        ),
        (
            "list_comment_revisions",
            json!({"project":"ops","issue":"23","comment_version":13,"after":1}),
            "/instances/work/v1/projects/ops/issues/23/comments/13/history",
            "after=1",
            "updated comment",
        ),
    ];
    for (tool, args, _, _, expected) in &read_cases {
        let result = run(tool, args.clone()).await.1;
        assert_eq!(result["result"]["isError"], false, "{result}");
        assert!(
            result["result"]["structuredContent"]
                .to_string()
                .contains(expected)
        );
    }
    let actions = run(
        "list_routed_issue_actions",
        json!({"project":"ops","issue":"23"}),
    )
    .await
    .1;
    assert_eq!(
        actions["result"]["structuredContent"]["pull_requests"][0]["url"],
        "https://example.test/pull/1"
    );
    let evidence = json!(["7f5cb82f-6f4e-4261-a5f5-30ee060241a2"]);
    let transition = run(
        "take_routed_issue_action",
        json!({
            "project":"ops","issue":"23","action":"complete","base_version":12,
            "workflow_revision":7,"evidence_versions":evidence
        }),
    )
    .await
    .1;
    assert_eq!(transition["result"]["isError"], true);
    assert!(
        transition["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("HTTP 409")
    );
    let h = hits.lock().unwrap();
    assert_eq!(h.len(), 10);
    assert_eq!(
        (h[8].method.as_str(), h[8].path.as_str()),
        (
            "GET",
            "/instances/work/v1/integration/projects/ops/issues/23/workflow"
        )
    );
    assert_eq!(
        (h[9].method.as_str(), h[9].path.as_str()),
        (
            "POST",
            "/instances/work/v1/integration/projects/ops/issues/23/transition/complete"
        )
    );
    assert_eq!(
        h[9].body,
        json!({"base_version":12,"workflow_revision":7,"evidence_versions":evidence})
    );
    for (hit, (_, _, path, query, _)) in h[4..].iter().zip(read_cases) {
        assert_eq!(
            (hit.method.as_str(), hit.path.as_str(), hit.query.as_str()),
            ("GET", path, query)
        );
    }
    assert_eq!(
        h[3].path,
        format!("/instances/work/v1/projects/ops/issues/{upper_uuid}")
    );
    assert!(h.iter().all(|hit| hit.authorized));
    assert_eq!(
        (&*h[0].method, &*h[0].path),
        ("GET", "/instances/work/v1/projects/ops/issues/23")
    );
    assert_eq!(
        (&*h[1].path, &*h[1].query),
        (
            "/instances/work/v1/projects/ops/issues",
            "state=00000000-0000-0000-0000-000000000034&workflow=00000000-0000-0000-0000-000000000012&effective_status=parked&include_duplicates=true&include_terminal=true&limit=2&cursor=c+1"
        )
    );
    assert_eq!(
        (&*h[2].method, &*h[2].path),
        ("POST", "/instances/work/v1/projects/ops/issues/23/comments")
    );
    assert_eq!(
        h[2].body,
        json!({"request_id":write["request_id"],"body":"test note"})
    );
    task.abort();
}
mod config;
mod context_write;
mod knowledge;
mod runs;

mod artifacts;

mod triage;

mod relations;

mod lifecycle;

#[tokio::test]
async fn optional_request_ids_are_recoverable_from_write_errors() {
    // Capture body + URI (inline artifacts carry the ID in the query).
    let seen = Arc::new(Mutex::new(Vec::new()));
    let capture = seen.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let capture = capture.clone();
        async move {
            let (parts, body) = req.into_parts();
            let bytes = to_bytes(body, 32768).await.unwrap();
            let wire = (parts.method, parts.uri, bytes);
            let mut hits = capture.lock().unwrap();
            let replay = hits.contains(&wire);
            let create = wire.1.path().ends_with("/issues");
            hits.push(wire);
            if replay && create {
                Json(json!({"issue_id":"37452734-fef8-482d-838a-fff1232d1414"})).into_response()
            } else {
                (StatusCode::BAD_GATEWAY, "upstream-private").into_response()
            }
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
    let (_, listing) = frame(&app, "tools/list", json!({}), true, host, None).await;
    let tools = listing["result"]["tools"].as_array().unwrap();
    let state = "37452734-fef8-482d-838a-fff1232d1414";
    let mut ids = std::collections::HashSet::new();
    for (name, mut args) in [
        (
            "create_issue",
            json!({"project":"ops","title":"private-input"}),
        ),
        (
            "append_issue_comment",
            json!({"project":"ops","issue":"23","base_version":2,"body":"private-input"}),
        ),
        (
            "append_journal",
            json!({"project":"ops","state":state,"entry":"private-input"}),
        ),
        (
            "replace_journal",
            json!({"project":"ops","state":state,"base_version":3,"body":"private-input"}),
        ),
        (
            "attach_issue_artifact",
            json!({"project":"ops","issue":"23","base_version":2,"name":"note","artifact":{"kind":"text","text":"private-input"}}),
        ),
    ] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        assert_eq!(
            tool["inputSchema"]["properties"]["request_id"]["format"],
            "uuid"
        );
        assert!(
            !tool["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("request_id"))
        );
        assert_eq!(tool["annotations"]["idempotentHint"], false);
        let n = seen.lock().unwrap().len();
        let (_, res) = run(name, args.clone()).await;
        let error = &res["result"];
        assert_eq!(error["isError"], true, "{name}: {res}");
        let id = error["structuredContent"]["request_id"].as_str().unwrap();
        assert_eq!(uuid::Uuid::parse_str(id).unwrap().get_version_num(), 4);
        assert!(ids.insert(id.to_owned()));
        assert!(error["content"][0]["text"].as_str().unwrap().contains(id));
        assert!(!error.to_string().contains("private"));
        {
            let hits = seen.lock().unwrap();
            assert_eq!(hits.len(), n + 1);
            let (_, uri, body) = &hits[n];
            if name == "attach_issue_artifact" {
                let field = format!("request_id={id}");
                assert!(uri.query().unwrap().split('&').any(|p| p == field));
            } else {
                assert_eq!(
                    serde_json::from_slice::<Value>(body).unwrap()["request_id"],
                    id
                );
            }
        }
        args["request_id"] = json!(id);
        let (_, replayed) = run(name, args.clone()).await;
        {
            let hits = seen.lock().unwrap();
            assert_eq!(hits.len(), n + 2);
            assert_eq!(hits[n], hits[n + 1]);
        }
        if name == "create_issue" {
            assert_eq!(replayed["result"]["isError"], false);
            assert_eq!(
                replayed["result"]["structuredContent"],
                json!({"issue_id":state})
            );
        }
        for invalid in [Value::Null, json!("not-a-uuid")] {
            args["request_id"] = invalid;
            let (_, bad) = run(name, args.clone()).await;
            assert_eq!(bad["result"]["isError"], true);
            assert!(bad["result"].get("structuredContent").is_none());
        }
        assert_eq!(seen.lock().unwrap().len(), n + 2);
    }
    let (_, unrelated) = run(
        "edit_issue_title",
        json!({"project":"ops","issue":"23","base_version":2,"title":"private-input"}),
    )
    .await;
    assert_eq!(unrelated["result"]["isError"], true);
    assert!(unrelated["result"].get("structuredContent").is_none());
    let hits = seen.lock().unwrap();
    assert!(
        serde_json::from_slice::<Value>(&hits.last().unwrap().2)
            .unwrap()
            .get("request_id")
            .is_none()
    );
    task.abort();
}

#[tokio::test]
async fn server_info_uses_one_authenticated_request_and_handles_older_upstreams() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&hits);
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        let observed = Arc::clone(&observed);
        async move {
            assert_eq!(req.method(), "GET");
            assert_eq!(req.uri(), "/instances/work/v1/integration/server-info");
            assert_eq!(req.headers()["authorization"], "Bearer sk-she-for-test");
            match observed.fetch_add(1, Ordering::SeqCst) {
                0 => (
                    StatusCode::OK,
                    Json(json!({"version":"9.8.7","extra":"private"})),
                ),
                1 => (StatusCode::NOT_FOUND, Json(json!({}))),
                2 => (StatusCode::FORBIDDEN, Json(json!({"secret":"private"}))),
                _ => (StatusCode::OK, Json(json!({"version":"9.8.7 invalid"}))),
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
    let run = |arguments: Value| {
        frame(
            &app,
            "tools/call",
            json!({"name":"server_info","arguments":arguments}),
            true,
            authority,
            None,
        )
    };
    for args in [json!({"instance":"elsewhere"}), json!([])] {
        let (_, malformed) = run(args).await;
        assert_eq!(malformed["result"]["isError"], true);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    for (index, version) in [json!("9.8.7"), Value::Null].into_iter().enumerate() {
        let (_, actual) = run(json!({})).await;
        assert_eq!(actual["result"]["isError"], false, "{actual}");
        assert_eq!(
            actual["result"]["structuredContent"],
            json!({"adapter_version":env!("CARGO_PKG_VERSION"), "server_version":version})
        );
        assert_eq!(hits.load(Ordering::SeqCst), index + 1);
    }
    for (count, error) in [
        (3, "Shunt rejected the request (HTTP 403)"),
        (4, "invalid Shunt version response"),
    ] {
        let (_, actual) = run(json!({})).await;
        assert_eq!(actual["result"]["isError"], true);
        assert_eq!(actual["result"]["content"][0]["text"], error);
        assert_eq!(hits.load(Ordering::SeqCst), count);
    }
    task.abort();
}
