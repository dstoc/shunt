use super::*;

const RUN: &str = "309aeaf7-fba8-4d6f-b06b-b0fb53bbb52d";
const PROJECT_RUNS: &str = "/instances/work/v1/projects/ops/runs";

#[tokio::test]
async fn run_and_usage_reads_use_one_scoped_get_and_project_only_known_fields() {
    let official_run = json!({
        "run_id": RUN, "workflow_id": RUN, "state_id": RUN, "model": "configured-model",
        "effort": "high", "status": "finished", "registered_at": 3,
        "started_at": 4, "settled_at": 5
    });
    let official_claim = json!({"issue_id": RUN, "number": 7, "outcome": "stalled"});
    let official_usage = json!({
        "run_id": RUN, "model": "configured-model", "effort": "high", "settled_at": 5,
        "counters": {"input_tokens":u64::MAX, "output_tokens":0, "cache_read_tokens":null, "cache_write_tokens":null}
    });
    let mut run = official_run.clone();
    run["runner"] = json!("private");
    run["launch"] = json!({"run_key":"private"});
    let mut detail = run.clone();
    let mut claim = official_claim.clone();
    claim["execution_id"] = json!("private");
    detail["claims"] = json!([claim]);
    detail["claims_truncated"] = json!(true);
    let mut usage = official_usage.clone();
    usage["raw"] = json!({"cost":"private"});
    usage["counters"]["billing"] = json!("private");

    let hits = Arc::new(Mutex::new(Vec::new()));
    let captures = hits.clone();
    let upstream = Router::new().fallback(move |request: Request<Body>| {
        let path = request.uri().path().to_owned();
        let query = request.uri().query().unwrap_or("").to_owned();
        assert_eq!(request.method(), axum::http::Method::GET);
        assert_eq!(request.headers()["authorization"], "Bearer sk-she-for-test");
        captures.lock().unwrap().push((path.clone(), query));
        let response = if path == PROJECT_RUNS {
            json!({"items":[run],"next_cursor":"run+&=","launch_input":"private"})
        } else if path == format!("{PROJECT_RUNS}/{RUN}") {
            detail.clone()
        } else if path == format!("{PROJECT_RUNS}/usage") {
            let mut absent = usage.clone();
            absent["counters"] = Value::Null;
            json!({"items":[usage,absent],"next_cursor":"usage+&=","report":"private"})
        } else if path == format!("{PROJECT_RUNS}/{RUN}/usage") {
            usage.clone()
        } else {
            panic!("unexpected request: {path}")
        };
        async move { Json(response) }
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

    assert_eq!(
        api.call("list_runs", json!({"project":"ops","cursor":"run+&="}))
            .await
            .unwrap(),
        json!({"items":[official_run],"next_cursor":"run+&="})
    );
    let mut expected_detail = official_run;
    expected_detail["claims"] = json!([official_claim]);
    expected_detail["claims_truncated"] = json!(true);
    assert_eq!(
        api.call("show_run", json!({"project":"ops","run":RUN}))
            .await
            .unwrap(),
        expected_detail
    );
    let mut absent = official_usage.clone();
    absent["counters"] = Value::Null;
    assert_eq!(
        api.call(
            "list_run_usage",
            json!({"project":"ops","since":-1,"until":6,"cursor":"usage+&="})
        )
        .await
        .unwrap(),
        json!({"items":[official_usage,absent],"next_cursor":"usage+&="})
    );
    assert_eq!(
        api.call("show_run_usage", json!({"project":"ops","run":RUN}))
            .await
            .unwrap(),
        official_usage
    );
    for (name, args) in [
        ("list_runs", json!({"project":"other/ops"})),
        ("list_runs", json!({"project":"ops","cursor":"\n"})),
        (
            "list_runs",
            json!({"project":"ops","cursor":"x".repeat(4097)}),
        ),
        ("show_run", json!({"project":"ops","run":"../usage"})),
        (
            "list_run_usage",
            json!({"project":"ops","since":6,"until":6}),
        ),
        ("list_run_usage", json!({"project":"ops","since":0})),
        (
            "show_run_usage",
            json!({"project":"ops","run":RUN,"instance":"other"}),
        ),
    ] {
        assert!(api.call(name, args).await.is_err(), "{name}");
    }
    assert_eq!(
        *hits.lock().unwrap(),
        [
            (PROJECT_RUNS.to_owned(), "cursor=run%2B%26%3D".to_owned()),
            (format!("{PROJECT_RUNS}/{RUN}"), String::new()),
            (
                format!("{PROJECT_RUNS}/usage"),
                "since=-1&until=6&cursor=usage%2B%26%3D".to_owned()
            ),
            (format!("{PROJECT_RUNS}/{RUN}/usage"), String::new())
        ]
    );
    task.abort();
}
