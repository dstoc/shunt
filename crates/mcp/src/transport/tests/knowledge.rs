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
