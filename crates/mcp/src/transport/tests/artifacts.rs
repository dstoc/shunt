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
