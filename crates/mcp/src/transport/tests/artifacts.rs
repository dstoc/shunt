use super::*;

#[tokio::test]
async fn artifact_tools_perform_one_metadata_get_and_omit_all_payload_fields() {
    const ROUTE: &str = "/instances/work/v1/projects/ops/issues/23/artifacts";
    const NAME: &str = "QA/Proof & notes?";
    let official = json!({
        "version_id":"309aeaf7-fba8-4d6f-b06b-b0fb53bbb52d","kind":"folder",
        "issue_version":11,"version":7,"content_type":null
    });
    let mut unfiltered = official.clone();
    unfiltered["manifest"] = json!([{"path":"private","sha256":"private"}]);
    unfiltered["content"] = json!("private");
    let hits = Arc::new(Mutex::new(Vec::new()));
    let captures = hits.clone();
    let upstream = Router::new().fallback(move |request: Request<Body>| {
        let path = request.uri().path().to_owned();
        let query = request.uri().query().unwrap_or("").to_owned();
        assert_eq!(request.method(), axum::http::Method::GET);
        assert_eq!(request.headers()["authorization"], "Bearer sk-she-for-test");
        captures.lock().unwrap().push((path.clone(), query));
        let output = match path.strip_prefix(ROUTE) {
            Some("") => unfiltered.clone(),
            Some("/names") => {
                let mut item = unfiltered.clone();
                item["name"] = json!(NAME);
                json!({"items":[item],"next_after":NAME,"private":"not allowed"})
            }
            Some("/versions") => json!({
                "name":NAME,"current":unfiltered,"history":[unfiltered],
                "next_before":7,"private":"not allowed"
            }),
            _ => panic!("unexpected artifact request {path}"),
        };
        async move { Json(output) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let api = Api::new(
        &format!("http://{address}"),
        "work",
        "sk-she-for-test".into(),
    )
    .unwrap();
    for (tool, arguments) in [
        (
            "list_issue_artifacts",
            json!({"project":"work/ops","issue":"23"}),
        ),
        (
            "list_issue_artifacts",
            json!({"project":"ops","issue":"23","after":"\n"}),
        ),
        (
            "show_issue_artifact",
            json!({"project":"ops","issue":"23","name":"Proof","version":0}),
        ),
        (
            "list_issue_artifact_versions",
            json!({"project":"ops","issue":"other/23","name":"Proof","before":7}),
        ),
        (
            "list_issue_artifact_versions",
            json!({"project":"ops","issue":"23","name":"Proof","before":0}),
        ),
        (
            "show_issue_artifact",
            json!({"project":"ops","issue":"23","name":"é".repeat(65)}),
        ),
    ] {
        assert!(api.call(tool, arguments).await.is_err());
    }
    assert!(hits.lock().unwrap().is_empty());
    let mut named = official.clone();
    named["name"] = json!(NAME);
    assert_eq!(
        api.call(
            "list_issue_artifacts",
            json!({"project":"ops","issue":"23","after":NAME})
        )
        .await
        .unwrap(),
        json!({"items":[named],"next_after":NAME})
    );
    assert_eq!(
        api.call(
            "show_issue_artifact",
            json!({"project":"ops","issue":"23","name":NAME,"version":7})
        )
        .await
        .unwrap(),
        official
    );
    assert_eq!(
        api.call(
            "list_issue_artifact_versions",
            json!({"project":"ops","issue":"23","name":NAME,"before":8})
        )
        .await
        .unwrap(),
        json!({"name":NAME,"current":official,"history":[official],"next_before":7})
    );
    assert_eq!(
        hits.lock().unwrap().as_slice(),
        [
            (
                format!("{ROUTE}/names"),
                "after=QA%2FProof+%26+notes%3F".into()
            ),
            (
                ROUTE.into(),
                "name=QA%2FProof+%26+notes%3F&version=7".into()
            ),
            (
                format!("{ROUTE}/versions"),
                "name=QA%2FProof+%26+notes%3F&before=8".into()
            )
        ]
    );
    task.abort();
}

#[tokio::test]
async fn attach_inline_uses_one_raw_scoped_request_or_zero_for_invalid_inputs() {
    use ring::digest::{SHA256, digest};
    use shunt_api::artifacts::Upload;
    const RID: &str = "a2bb73c0-cae0-40ed-b2ba-ea5e5d8214d7";
    const VID: &str = "b10aef2c-dfc1-416e-8d52-4eb5ae00aaff";
    let hits = Arc::new(Mutex::new(Vec::new()));
    let captured = hits.clone();
    let upstream=Router::new().fallback(move |req: Request<Body>| {
        let captured=captured.clone();
        async move {
            let (parts, body)=req.into_parts();
            assert_eq!(parts.method, axum::http::Method::POST);
            assert_eq!(parts.uri.path(),"/instances/work/v1/projects/ops/issues/23/artifacts");
            assert_eq!(parts.headers["authorization"], "Bearer sk-she-for-test");
            let axum::extract::Query(q)=axum::extract::Query::<Upload>::try_from_uri(&parts.uri).unwrap();
            let bytes=to_bytes(body,65536).await.unwrap();
            assert_eq!(q.request_id.to_string(),RID);
            assert_eq!(q.base_version,9);
            assert_eq!(q.sha256,hex::encode(digest(&SHA256,&bytes)));
            assert!(q.project.is_none());
            captured.lock().unwrap().push((q.kind.as_str(),q.content_type,bytes));
            let result = match q.name.as_str(){
                "conflict" => (StatusCode::CONFLICT,json!({"message":"PRIVATE upstream"})),
                "malformed" => (StatusCode::OK,json!({"version_id":"PRIVATE upstream","version":1,"issue_version":11})),
                "server" => (StatusCode::INTERNAL_SERVER_ERROR,json!({"message":"PRIVATE upstream"})),
                _ => (StatusCode::OK,json!({"version_id":VID,"version":1,"issue_version":10,"extra":"PRIVATE upstream"}))
            };
            (result.0,Json(result.1))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let api = Api::new(&format!("http://{addr}"), "work", "sk-she-for-test".into()).unwrap();
    let events = Events::open(
        &temp.path().join("events.sqlite"),
        "https://callback.example",
        api.clone(),
    )
    .unwrap();
    let host = "127.0.0.1:8432";
    let app = router(host.parse().unwrap(), api, Arc::new(events));
    let args = |name: &str, artifact: Value| json!({"project":"ops","issue":"23","name":name,"request_id":RID,"base_version":9,"artifact":artifact});
    let call = |tool: &'static str, args: Value| {
        frame(
            &app,
            "tools/call",
            json!({"name":tool,"arguments":args}),
            true,
            host,
            None,
        )
    };
    const TOOL: &str = "attach_issue_artifact";
    for invalid in [
        json!({"kind":"text","text":"a".repeat(65537)}),
        json!({"kind":"text","text":"a","content_type":"foo/*"}),
        json!({"kind":"file","path":"/none"}),
        json!({"kind":"file","content_base64":"!!"}),
        json!({"kind":"file","content_base64":"AAAA".repeat(21846)}),
        json!({"kind":"folder","files":[]}),
        json!({"kind":"link","url":"https://u@example.test/"}),
        json!({"kind":"link","url":"https:/example.test/"}),
        json!({"kind":"pull_request","url":"http://example.test/"}),
        json!({"kind":"link","url":"https://example.test/","content_type":"text/plain"}),
    ] {
        assert_eq!(
            call(TOOL, args("proof", invalid)).await.1["result"]["isError"],
            true
        );
    }
    let oversized = args("proof", json!({"kind":"text","text":"x".repeat(35000)}));
    assert_eq!(
        call("show_issue_artifact", oversized).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let mut cross = args("proof", json!({"kind":"text","text":"ok"}));
    cross["project"] = json!("work/ops");
    assert_eq!(call(TOOL, cross).await.1["result"]["isError"], true);
    assert!(hits.lock().unwrap().is_empty());

    let max = "\0".repeat(65536);
    for (input, kind, raw, mime) in [
        (
            json!({"kind":"text","text":max,"content_type":"text/markdown"}),
            "text",
            max.as_str(),
            Some("text/markdown"),
        ),
        (
            json!({"kind":"file","content_base64":"YWJj","content_type":"application/octet-stream"}),
            "file",
            "abc",
            Some("application/octet-stream"),
        ),
        (json!({"kind":"text","text":""}), "text", "", None),
        (
            json!({"kind":"link","url":"http://example.test/a?x=%2f"}),
            "link",
            "http://example.test/a?x=%2f",
            None,
        ),
        (
            json!({"kind":"pull_request","url":"https://example.test/pr/2"}),
            "pull_request",
            "https://example.test/pr/2",
            None,
        ),
    ] {
        let (status, v) = call(TOOL, args("proof & notes", input)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            v["result"]["structuredContent"],
            json!({"version_id":VID,"version":1,"issue_version":10}),
            "{v}"
        );
        assert!(!v.to_string().contains("PRIVATE"));
        let history = hits.lock().unwrap();
        let h = history.last().unwrap();
        assert_eq!(
            (h.0, h.1.as_deref(), h.2.as_ref()),
            (kind, mime, raw.as_bytes())
        );
    }
    for (name, expected) in [
        ("conflict", "409"),
        ("server", "outcome unknown"),
        ("malformed", "outcome unknown"),
    ] {
        let v = call(TOOL, args(name, json!({"kind":"text","text":"proof"})))
            .await
            .1;
        assert_eq!(v["result"]["isError"], true);
        assert!(
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
        assert!(!v.to_string().contains("PRIVATE"));
    }
    assert_eq!(hits.lock().unwrap().len(), 8); // Never preflight, fetch submitted URLs or retry.
    server.abort();
}

#[tokio::test]
async fn artifact_content_uses_exact_scoped_gets_and_bounds_upstream_bytes() {
    use shunt_api::artifacts::LIMIT;
    const ROUTE: &str = "/instances/work/v1/projects/ops/issues/23/artifacts";
    const ID: &str = "309aeaf7-fba8-4d6f-b06b-b0fb53bbb52d";
    let hits = Arc::new(Mutex::new(Vec::new()));
    let captures = hits.clone();
    let upstream = Router::new().fallback(move |req: Request<Body>| {
        assert_eq!(req.method(), axum::http::Method::GET);
        assert_eq!(req.headers()["authorization"], "Bearer sk-she-for-test");
        let path = req.uri().path().to_owned();
        let query = req.uri().query().unwrap_or_default().to_owned();
        captures.lock().unwrap().push((path.clone(), query));
        async move {
            if path == ROUTE {
                Json(
                    json!({"version":7,"version_id":ID,"kind":"file","issue_version":11,
                    "content_type":null}),
                )
                .into_response()
            } else {
                assert_eq!(path, format!("{ROUTE}/{ID}"));
                vec![0u8; LIMIT + 1].into_response()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let api = Api::new(
        &format!("http://{address}"),
        "work",
        "sk-she-for-test".into(),
    )
    .unwrap();
    for input in [
        json!({"project":"wrong/ops","issue":"23","name":"file","version":7}),
        json!({"project":"ops","issue":"23","name":"file","version":7,"member_path":"../outside"}),
        json!({"project":"ops","issue":"23","name":"file"}),
    ] {
        assert!(api.read_artifact_content(input).await.is_err());
    }
    assert!(hits.lock().unwrap().is_empty());
    let error = api
        .read_artifact_content(
            json!({"project":"ops","issue":"23","name":"QA/Proof & notes?","version":7}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Shunt response exceeds size limit");
    assert_eq!(
        hits.lock().unwrap().as_slice(),
        [
            (
                ROUTE.into(),
                "name=QA%2FProof+%26+notes%3F&version=7".into()
            ),
            (format!("{ROUTE}/{ID}"), String::new())
        ],
    );
    task.abort();
}
