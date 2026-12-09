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
        "workflow_id":"work", "workflow_revision":7, "workflow_state":null,
        "workflow_state_name":null, "workflow_state_kind":null, "state_entry_version":null,
        "proposal_status":null, "manually_parked":false, "labels":["example"],
        "duplicate_of":null, "blocked_by":[{"issue_id":"a","canonical_issue_id":"b","extra":true}],
        "blocked_by_truncated":true, "blocks":[], "blocks_truncated":false, "added_later":42
    })
}

fn upstream_page() -> Value {
    json!({"items":[{"issue_id":"f25a732c-325f-4d03-b8f5-672647f7aac9","number":23,
        "title":"Example","version":12,"workflow_revision":7,"workflow_state":null,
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
            json!({"project":"ops","limit":2,"cursor":"c 1"})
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
mod config;
mod context_write;
mod knowledge;
mod runs;

mod artifacts;

mod triage;

mod relations;

mod lifecycle;
